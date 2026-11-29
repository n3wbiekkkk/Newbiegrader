use anyhow::{bail, Context, Result};
use chrono::Utc;
use newbie_core::{tests_hash, HostSettings, Language, Problem, GRADER_VERSION};
use newbie_db::DatabaseClient;
use newbie_grader::runner::run_isolated_sync;
use newbie_grader::sandbox::{assert_healthy, is_linux_root, netns_available, verify_network_filter, JobResources};
use newbie_policy::{DisclosureSource, PublicationInfo, SubmissionDisclosure};
use newbie_problems::backend_files::validate_files;
use newbie_problems::catalog::ProblemCatalog;
use newbie_problems::store::{problem_source, serialize_problem, serialize_problem_metadata, ProblemError};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

pub const OVERALL_TIMEOUT_S: f64 = 240.0;
pub const RUN_BUDGET_S: f64 = 30.0;
pub const HEARTBEAT_SECONDS: u64 = 10;
pub const LEASE_SECONDS: i64 = 300;

fn env_flag(name: &str) -> bool {
    matches!(
        std::env::var(name)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

pub fn judge_isolation_posture(
    role: &str,
    strict: bool,
    acknowledged: bool,
    can_sandbox: bool,
    netns_ok: bool,
) -> Result<&'static str> {
    if role == "api" {
        return Ok("api");
    }
    if strict {
        if !can_sandbox {
            bail!(
                "GRADER_REQUIRE_NETNS=1 needs a Linux+root judge runtime \
                 (this host cannot drop privileges or isolate networks); refusing to boot workers"
            );
        }
        if !netns_ok {
            bail!(
                "GRADER_REQUIRE_NETNS=1 but unshare(CLONE_NEWNET) is unavailable on this host; \
                 refusing to boot workers"
            );
        }
        return Ok("strict");
    }
    if acknowledged {
        return Ok("acknowledged");
    }
    if can_sandbox {
        bail!(
            "Linux+root judge runtime must declare its isolation posture: set \
             GRADER_REQUIRE_NETNS=1 or GRADER_ALLOW_UNISOLATED_JUDGE=1; refusing to boot workers"
        );
    }
    Ok("dev")
}

#[derive(Clone)]
pub struct WorkerConfig {
    pub role: String,
    pub queue_mode: String,
    pub judge_workers: usize,
    pub capacity_dir: PathBuf,
    pub settings: HostSettings,
}

impl WorkerConfig {
    pub fn from_env() -> Self {
        let role = std::env::var("GRADER_ROLE")
            .unwrap_or_else(|_| "combined".into())
            .trim()
            .to_ascii_lowercase();
        let queue_mode = std::env::var("GRADER_QUEUE_MODE")
            .unwrap_or_else(|_| "local".into())
            .trim()
            .to_ascii_lowercase();
        let settings = HostSettings::default();
        let judge_workers = std::env::var("GRADER_JUDGE_WORKERS")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(1)
            .max(1);
        let capacity_dir = PathBuf::from(
            std::env::var("GRADER_CAPACITY_DIR")
                .unwrap_or_else(|_| "/tmp/newbiegrader-capacity".into()),
        );
        Self {
            role,
            queue_mode,
            judge_workers,
            capacity_dir,
            settings,
        }
    }
}

pub async fn validate_runtime(cfg: &WorkerConfig, db: Option<&dyn DatabaseClient>) -> Result<()> {
    validate_files(&cfg.role, false).map_err(|e| anyhow::anyhow!("{}", e))?;
    if !matches!(cfg.queue_mode.as_str(), "local" | "database") {
        bail!("GRADER_QUEUE_MODE must be local or database");
    }
    if !matches!(cfg.role.as_str(), "combined" | "api" | "worker") {
        bail!("GRADER_ROLE must be combined, api or worker");
    }
    let src = problem_source().map_err(|e| anyhow::anyhow!("{}", e))?;
    if src == "supabase" && db.is_none() {
        bail!("GRADER_PROBLEM_SOURCE=supabase needs SUPABASE_URL + SUPABASE_KEY");
    }
    if cfg.role != "combined"
        && (cfg.queue_mode != "database"
            || std::env::var("SESSION_SECRET")
                .unwrap_or_default()
                .trim()
                .is_empty())
    {
        bail!("separated roles require database mode and stable SESSION_SECRET");
    }

    let strict = env_flag("GRADER_REQUIRE_NETNS");
    let acknowledged = env_flag("GRADER_ALLOW_UNISOLATED_JUDGE");
    let can_sandbox = is_linux_root();
    let netns_ok = if cfg.role != "api" && strict && can_sandbox {
        tokio::task::spawn_blocking(netns_available).await?
    } else {
        false
    };

    let posture = judge_isolation_posture(&cfg.role, strict, acknowledged, can_sandbox, netns_ok)?;
    if cfg.role != "api" {
        tokio::task::spawn_blocking(|| {
            let _ = JobResources::acquire()?;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
    }
    if can_sandbox && cfg.role != "api" {
        tokio::task::spawn_blocking(verify_network_filter)
            .await?
            .context("Linux judge requires a network syscall filter; refusing to boot workers")?;
    }
    if posture == "dev" {
        eprintln!("[worker] dev judge runtime: rlimits-only (set GRADER_REQUIRE_NETNS=1 on public hosts)");
    }
    if cfg.queue_mode == "database" {
        let client = db.context("database mode requires Supabase client")?;
        client.rpc("judge_queue_diagnostics", json!({})).await?;
    }
    Ok(())
}

struct HostSlotGuard {
    _file: File,
}

async fn acquire_host_slot(capacity_dir: &PathBuf, judge_workers: usize) -> Result<HostSlotGuard> {
    fs::create_dir_all(capacity_dir)?;
    loop {
        for idx in 0..judge_workers {
            let p = capacity_dir.join(format!("slot-{}.lock", idx));
            let file = OpenOptions::new().create(true).read(true).write(true).open(&p)?;
            #[cfg(unix)]
            {
                use std::os::unix::io::AsRawFd;
                let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                if rc == 0 {
                    return Ok(HostSlotGuard { _file: file });
                }
            }
            #[cfg(not(unix))]
            {
                return Ok(HostSlotGuard { _file: file });
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

struct WorkerDisclosureSource {
    catalog: Arc<ProblemCatalog>,
}

impl DisclosureSource for WorkerDisclosureSource {
    fn contests(&self) -> Result<Vec<Value>> {
        Ok(Vec::new())
    }
    fn peer_contests(&self) -> Result<Vec<Value>> {
        Ok(Vec::new())
    }
    fn publication(&self, _pid: &str) -> Result<Option<PublicationInfo>> {
        Ok(None)
    }
    fn sample_names(&self, pid: &str) -> HashSet<String> {
        self.catalog
            .all_problems()
            .get(pid)
            .map(|p| p.sample_names().into_iter().collect())
            .unwrap_or_default()
    }
    fn resolve_pid(&self, token: &str) -> String {
        self.catalog.resolve(token)
    }
    fn is_admin(&self, _email: &str) -> bool {
        false
    }
    fn contest(&self, _cid: &str) -> Result<Option<Value>> {
        Ok(None)
    }
}

fn lang_ext(lang: &str) -> &'static str {
    Language::from_name(lang)
        .map(|l| l.default_ext())
        .unwrap_or(".py")
}

#[derive(Debug, Default)]
pub struct Completion {
    pub result: Option<Value>,
    pub stored: Option<Value>,
    pub error: String,
    pub submission: Option<Value>,
}

pub fn build_submission_row(job: &Value, result: &Value, stored: &Value) -> Value {
    let results = stored
        .get("results")
        .cloned()
        .unwrap_or_else(|| Value::Array(vec![]));
    let mut row = serde_json::Map::new();
    row.insert("problem".into(), json!(job.get("problem").and_then(|v| v.as_str()).unwrap_or("")));
    row.insert("language".into(), json!(job.get("language").and_then(|v| v.as_str()).unwrap_or("")));
    row.insert("filename".into(), job.get("filename").cloned().unwrap_or(Value::Null));
    row.insert("name".into(), json!(job.get("name").and_then(|v| v.as_str()).unwrap_or("")));
    row.insert("user_email".into(), json!(job.get("user_email").and_then(|v| v.as_str()).unwrap_or("")));
    row.insert("verdict".into(), json!(result.get("verdict").and_then(|v| v.as_str()).unwrap_or("")));
    row.insert("accepted".into(), json!(result.get("accepted").and_then(|v| v.as_bool()).unwrap_or(false)));
    row.insert("passed".into(), json!(result.get("passed").and_then(|v| v.as_i64()).unwrap_or(0)));
    row.insert("total".into(), json!(result.get("total").and_then(|v| v.as_i64()).unwrap_or(0)));
    row.insert("score".into(), json!(result.get("score").and_then(|v| v.as_i64()).unwrap_or(0)));
    row.insert("counts".into(), result.get("counts").cloned().unwrap_or_else(|| json!({})));
    row.insert("results".into(), results);
    row.insert("code".into(), json!(job.get("source").and_then(|v| v.as_str()).unwrap_or("")));
    let ce: String = result
        .get("compile_error")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .chars()
        .take(4000)
        .collect();
    row.insert("detail".into(), json!(ce));
    let th = result
        .get("tests_hash")
        .or_else(|| job.get("tests_hash"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    row.insert("tests_hash".into(), json!(th));
    row.insert("grader_version".into(), json!(GRADER_VERSION));
    row.insert("kind".into(), json!(job.get("kind").and_then(|v| v.as_str()).unwrap_or("submit")));
    row.insert("contest_id".into(), job.get("contest_id").cloned().unwrap_or(Value::Null));
    row.insert("job_id".into(), job.get("id").cloned().unwrap_or(Value::Null));
    let has_target = job
        .get("target_id")
        .map(|v| !v.is_null() && v.as_str() != Some(""))
        .unwrap_or(false);
    if !has_target {
        if let Some(created) = job.get("created_at") {
            row.insert("created_at".into(), created.clone());
        }
    }
    Value::Object(row)
}

pub async fn prepare_and_judge<D: DisclosureSource>(
    job: &Value,
    catalog: &Arc<ProblemCatalog>,
    disclosure: &SubmissionDisclosure<D>,
    db: Option<&dyn DatabaseClient>,
    settings: &HostSettings,
    use_heartbeat_db: bool,
    worker_id: Option<&str>,
) -> Completion {
    let jid = job.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let playground = job.get("kind").and_then(|v| v.as_str()) == Some("playground");
    let slug = job.get("problem").and_then(|v| v.as_str()).unwrap_or("");

    let mut prob: Option<Problem> = catalog.all_problems().get(slug).cloned();
    if !playground && problem_source().ok().as_deref() == Some("supabase") {
        let Some(client) = db else {
            return Completion {
                error: "problem store unavailable".into(),
                ..Default::default()
            };
        };
        match catalog.store().load_problem_supabase(client, slug).await {
            Ok(loaded) => {
                let actual_hash = tests_hash(&loaded);
                if let Some(expected_hash) = job.get("tests_hash").and_then(|v| v.as_str()) {
                    if !expected_hash.is_empty() && expected_hash != actual_hash {
                        return Completion {
                            error: "problem version changed; resubmit required".into(),
                            ..Default::default()
                        };
                    }
                }
                catalog.record_judged(&loaded, &actual_hash);
                prob = Some(loaded);
            }
            Err(ProblemError::NotFound(_)) => {
                return Completion {
                    error: "unknown problem".into(),
                    ..Default::default()
                };
            }
            Err(_) => {
                return Completion {
                    error: "problem store unavailable".into(),
                    ..Default::default()
                };
            }
        }
    }

    if prob.is_none() && !playground {
        return Completion {
            error: format!("unknown problem: {}", slug),
            ..Default::default()
        };
    }
    if let Some(ref p) = prob {
        if !p.is_published {
            return Completion {
                error: format!("unknown problem: {}", slug),
                ..Default::default()
            };
        }
    }

    let ext = lang_ext(job.get("language").and_then(|v| v.as_str()).unwrap_or("python"));
    let reveal = job
        .get("reveal")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("samples");
    let source = job.get("source").and_then(|v| v.as_str()).unwrap_or("");

    let mut payload = serde_json::Map::new();
    payload.insert("problem".into(), prob.as_ref().map(|p| json!(p.pid)).unwrap_or(Value::Null));
    payload.insert("ext".into(), json!(ext));
    payload.insert("source".into(), json!(source));
    payload.insert("reveal".into(), json!(reveal));
    payload.insert("memory_cap_mb".into(), json!(settings.memory_cap_mb));
    payload.insert("judge_jobs".into(), json!(settings.judge_jobs));

    if let Some(ref p) = prob {
        if !playground {
            payload.insert("problem_data".into(), serialize_problem(p));
        } else {
            payload.insert("problem_data".into(), serialize_problem_metadata(p));
        }
    }
    if playground {
        if let Some(extra) = job.get("payload").and_then(|v| v.as_object()) {
            for (k, v) in extra {
                payload.insert(k.clone(), v.clone());
            }
        }
    }

    let timeout = if playground {
        payload
            .get("time_limit")
            .and_then(|v| v.as_f64())
            .unwrap_or(2.0)
            + RUN_BUDGET_S
    } else {
        OVERALL_TIMEOUT_S
    };

    let kind = if playground { "playground" } else { "submission" };
    let payload_val = Value::Object(payload);

    let exec_res = if use_heartbeat_db {
        let client = db.expect("db required for heartbeat");
        let wid = worker_id.unwrap_or("");
        let attempt = job.get("attempt").and_then(|v| v.as_i64()).unwrap_or(1);
        let jid_hb = jid.clone();
        let wid_hb = wid.to_string();

        let mut exec_fut = tokio::task::spawn_blocking(move || run_isolated_sync(kind, &payload_val, timeout));
        let hb_fut = async {
            loop {
                tokio::time::sleep(Duration::from_secs(HEARTBEAT_SECONDS)).await;
                let ok = client
                    .rpc(
                        "judge_queue_heartbeat",
                        json!({
                            "p_id": jid_hb,
                            "p_worker": wid_hb,
                            "p_attempt": attempt,
                            "p_lease_seconds": LEASE_SECONDS,
                        }),
                    )
                    .await
                    .ok()
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if !ok {
                    return Err::<(), anyhow::Error>(anyhow::anyhow!("judge ownership lost"));
                }
            }
        };

        tokio::select! {
            res = &mut exec_fut => {
                match res {
                    Ok(inner) => inner,
                    Err(e) => Err(anyhow::anyhow!("join error: {}", e)),
                }
            }
            hb = hb_fut => {
                exec_fut.abort();
                Err(hb.unwrap_err())
            }
        }
    } else {
        tokio::task::spawn_blocking(move || run_isolated_sync(kind, &payload_val, timeout))
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("join error: {}", e)))
    };

    let mut result = match exec_res {
        Ok(v) => v,
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("deadline exceeded") {
                return Completion {
                    error: "judging timed out (server overloaded?)".into(),
                    ..Default::default()
                };
            }
            return Completion {
                error: "internal judging error".into(),
                ..Default::default()
            };
        }
    };

    if let Some(err) = result.get("error").and_then(|v| v.as_str()) {
        return Completion {
            error: err.to_string(),
            ..Default::default()
        };
    }

    if playground {
        return Completion {
            result: Some(result.clone()),
            stored: Some(result),
            error: String::new(),
            submission: None,
        };
    }

    let completion_res = disclosure.completion_result(job, &result);
    let stored = disclosure.stored_result(job, &completion_res);
    let row = build_submission_row(job, &completion_res, &stored);

    if let Some(obj) = result.as_object_mut() {
        obj.insert("job_id".into(), json!(jid));
        obj.insert(
            "name".into(),
            json!(job.get("name").and_then(|v| v.as_str()).unwrap_or("")),
        );
    }
    let mut stored_mut = stored.clone();
    if let Some(obj) = stored_mut.as_object_mut() {
        obj.insert("job_id".into(), json!(jid));
        obj.insert(
            "name".into(),
            json!(job.get("name").and_then(|v| v.as_str()).unwrap_or("")),
        );
    }

    Completion {
        result: Some(completion_res),
        stored: Some(stored_mut),
        error: String::new(),
        submission: Some(row),
    }
}

pub async fn serve_workers(
    cfg: &WorkerConfig,
    db: Arc<dyn DatabaseClient>,
    catalog: Arc<ProblemCatalog>,
) -> Result<()> {
    if cfg.role == "api" {
        bail!("API role cannot start judge workers");
    }
    validate_runtime(cfg, Some(db.as_ref())).await?;
    let worker_base_id = format!("{}-{}", std::process::id(), Uuid::new_v4());

    let mut handles = Vec::with_capacity(cfg.judge_workers);
    for idx in 0..cfg.judge_workers {
        let cfg_c = cfg.clone();
        let db_c = Arc::clone(&db);
        let cat_c = Arc::clone(&catalog);
        let wid = format!("{}:{}", worker_base_id, idx);
        handles.push(tokio::spawn(async move {
            let source = WorkerDisclosureSource {
                catalog: Arc::clone(&cat_c),
            };
            let disclosure = SubmissionDisclosure::new(source);
            let mut poll_delay = 0.25_f64;
            loop {
                if let Err(e) = assert_healthy() {
                    eprintln!("[worker] fatal health check: {}", e);
                    std::process::exit(1);
                }
                let mut claimed_job: Option<Value> = None;
                let step = async {
                    let _slot = acquire_host_slot(&cfg_c.capacity_dir, cfg_c.judge_workers).await?;
                    let job_val = db_c
                        .rpc(
                            "judge_queue_claim",
                            json!({
                                "p_worker": wid,
                                "p_lease_seconds": LEASE_SECONDS,
                            }),
                        )
                        .await?;
                    if job_val.is_null() {
                        return Ok::<bool, anyhow::Error>(false);
                    }
                    claimed_job = Some(job_val.clone());
                    let completion = prepare_and_judge(
                        &job_val,
                        &cat_c,
                        &disclosure,
                        Some(db_c.as_ref()),
                        &cfg_c.settings,
                        true,
                        Some(&wid),
                    )
                    .await;
                    let jid = job_val.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    let attempt = job_val.get("attempt").and_then(|v| v.as_i64()).unwrap_or(1);
                    let p_result = completion.stored.or(completion.result).unwrap_or(Value::Null);
                    let _ = db_c
                        .rpc(
                            "judge_queue_finish",
                            json!({
                                "p_id": jid,
                                "p_worker": wid,
                                "p_attempt": attempt,
                                "p_error": completion.error,
                                "p_result": p_result,
                                "p_submission": completion.submission,
                            }),
                        )
                        .await?;
                    Ok(true)
                }
                .await;

                match step {
                    Ok(true) => poll_delay = 0.0,
                    Ok(false) => poll_delay = (poll_delay * 2.0).clamp(0.5, 1.0),
                    Err(e) => {
                        eprintln!("[worker] worker unavailable: {}", e);
                        poll_delay = (poll_delay * 2.0).clamp(1.0, 30.0);
                    }
                }
                drop(claimed_job);
                if poll_delay > 0.0 {
                    tokio::time::sleep(Duration::from_secs_f64(poll_delay)).await;
                }
            }
        }));
    }

    for h in handles {
        let _ = h.await;
    }
    let _ = Utc::now();
    let _ = HashMap::<String, String>::new();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_isolation_posture() {
        assert_eq!(
            judge_isolation_posture("api", true, false, false, false).unwrap(),
            "api"
        );
        assert!(judge_isolation_posture("worker", true, false, false, false).is_err());
        assert!(judge_isolation_posture("worker", true, false, true, false).is_err());
        assert_eq!(
            judge_isolation_posture("worker", true, false, true, true).unwrap(),
            "strict"
        );
        assert_eq!(
            judge_isolation_posture("worker", false, true, true, false).unwrap(),
            "acknowledged"
        );
        assert!(judge_isolation_posture("worker", false, false, true, false).is_err());
        assert_eq!(
            judge_isolation_posture("worker", false, false, false, false).unwrap(),
            "dev"
        );
    }
}
