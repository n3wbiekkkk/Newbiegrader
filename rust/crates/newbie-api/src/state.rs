use anyhow::Result;
use chrono::{DateTime, Utc};
use cookie::SameSite;
use ipnet::IpNet;
use newbie_core::{cpu_quota, enforced_memory_mb, ram_limit_mb, HostSettings, Language, Problem, GRADER_VERSION};
use newbie_db::{DatabaseClient, Filter, SelectQuery};
use newbie_policy::{
    contest_times_valid, normalize_email, read_snapshot, DisclosureSource, PublicationInfo,
    SubmissionDisclosure,
};
use newbie_problems::backend_files::file_backend;
use newbie_problems::store::{problem_source, ProblemError};
use newbie_problems::ProblemCatalog;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::session::{generate_token_32, origin_tuple, session_hash, RateLimiter, VerifiedUser};

#[derive(Clone)]
pub struct AppState {
    pub db: Option<Arc<dyn DatabaseClient>>,
    pub catalog: Arc<ProblemCatalog>,
    pub session_secret: Vec<u8>,
    pub frontend_url: String,
    pub cors_origins: Vec<String>,
    pub trusted_origins: HashSet<(String, String, u16)>,
    pub trusted_proxy_nets: Vec<IpNet>,
    pub cookie_secure: bool,
    pub cookie_samesite: SameSite,
    pub dev_mode: bool,
    pub admin_emails: HashSet<String>,
    pub google_client_id: String,
    pub google_client_secret: String,
    pub google_redirect_uri: String,
    pub supabase_auth_key: String,
    pub role: String,
    pub queue_mode: String,
    pub problem_source: String,
    pub queue_max: usize,
    pub overall_timeout_s: f64,
    pub settings: HostSettings,
    pub judge_workers: usize,
    pub reserve_mb: i64,
    pub per_job_mb: i64,
    pub fleet_status_file: String,
    pub static_dir: PathBuf,
    pub problems_dir: PathBuf,
    pub boot_time: Instant,
    pub build_sha256: String,
    pub rate_limiter: Arc<RateLimiter>,
    pub profile_name_cache: Arc<Mutex<HashMap<String, (String, Instant)>>>,
    pub contest_cache: Arc<RwLock<ContestCache>>,
    pub stats_cache: Arc<RwLock<Option<(Instant, Value)>>>,
    pub local_jobs: Arc<Mutex<HashMap<String, Value>>>,
    pub local_active: Arc<Mutex<HashMap<String, HashSet<String>>>>,
    pub local_queue_tx: Option<tokio::sync::mpsc::UnboundedSender<String>>,
}

#[derive(Default)]
pub struct ContestCache {
    pub fetched_at: Option<Instant>,
    pub rows: Vec<Value>,
    pub all_pids: HashSet<String>,
    pub hidden_pids: HashSet<String>,
}

pub fn norm_email(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

pub fn derive_capacity(cpu: f64, ram: i64) -> (usize, i64, i64, i64) {
    let reserve = (ram / 3).clamp(64, 192);
    let available = (ram - reserve).max(1);
    let requested = std::env::var("GRADER_MEMORY_CAP_MB")
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or_else(|| (ram / 2).max(64));

    let job_mb = |cap: i64| -> i64 {
        let rt = [Language::Python, Language::C, Language::Cpp]
            .iter()
            .map(|&l| enforced_memory_mb(cap, Some(l)))
            .max()
            .unwrap_or(cap);
        rt.max(cap.max(256)) + 64
    };

    let mut lo = 1i64;
    let mut hi = requested;
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        if job_mb(mid) <= available {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let cap = lo;
    let per_job = job_mb(cap);
    let safe = (cpu.floor() as i64).max(1).min((available / per_job).max(1)) as usize;
    let env_workers = std::env::var("GRADER_JUDGE_WORKERS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(safe);
    (env_workers.min(safe).max(1), cap, reserve, per_job)
}

impl AppState {
    pub fn from_env(
        db: Option<Arc<dyn DatabaseClient>>,
        catalog: Arc<ProblemCatalog>,
        local_queue_tx: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    ) -> Result<Self> {
        let cpu = cpu_quota();
        let ram = ram_limit_mb();
        let (judge_workers, cap_mb, reserve_mb, per_job_mb) = derive_capacity(cpu, ram);

        let secret_str = std::env::var("SESSION_SECRET").unwrap_or_default();
        let session_secret = if secret_str.trim().is_empty() {
            eprintln!("[web] WARNING: SESSION_SECRET not set, sessions die on restart");
            generate_token_32().into_bytes()
        } else {
            secret_str.trim().as_bytes().to_vec()
        };

        let frontend_url = std::env::var("FRONTEND_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:8000".into())
            .trim()
            .trim_end_matches('/')
            .to_string();
        let cors_raw = std::env::var("GRADER_CORS_ORIGINS").unwrap_or_default();
        let cors_origins: Vec<String> = cors_raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();

        let mut trusted_origins = HashSet::new();
        if let Some(t) = origin_tuple(&frontend_url) {
            trusted_origins.insert(t);
        }
        for c in &cors_origins {
            if let Some(t) = origin_tuple(c) {
                trusted_origins.insert(t);
            }
        }

        let mut trusted_proxy_nets = Vec::new();
        for part in std::env::var("GRADER_TRUSTED_PROXY_CIDRS")
            .unwrap_or_default()
            .split(',')
        {
            let p = part.trim();
            if !p.is_empty() {
                trusted_proxy_nets.push(p.parse::<IpNet>()?);
            }
        }

        let sec_env = std::env::var("SESSION_SECURE").unwrap_or_else(|_| "true".into());
        let cookie_secure = !sec_env.eq_ignore_ascii_case("false");
        let dev_mode = !cookie_secure;
        let cookie_samesite = match std::env::var("SESSION_SAMESITE")
            .unwrap_or_else(|_| "lax".into())
            .to_ascii_lowercase()
            .as_str()
        {
            "strict" => SameSite::Strict,
            "none" => SameSite::None,
            _ => SameSite::Lax,
        };

        let admin_emails: HashSet<String> = std::env::var("ADMIN_EMAILS")
            .unwrap_or_default()
            .split(',')
            .map(norm_email)
            .filter(|s| !s.is_empty())
            .collect();

        let role = std::env::var("GRADER_ROLE")
            .unwrap_or_else(|_| "combined".into())
            .trim()
            .to_ascii_lowercase();
        let queue_mode = std::env::var("GRADER_QUEUE_MODE")
            .unwrap_or_else(|_| "local".into())
            .trim()
            .to_ascii_lowercase();
        let p_source = problem_source().unwrap_or_else(|_| "local".into());
        let queue_max = std::env::var("GRADER_QUEUE_MAX")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(50);
        let overall_timeout_s = std::env::var("GRADER_OVERALL_TIMEOUT")
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|&v| v > 0.0)
            .unwrap_or_else(|| if cpu >= 2.0 { 90.0 } else { 240.0 });

        let settings = HostSettings {
            memory_cap_mb: cap_mb,
            judge_jobs: 1,
            cpu_quota: cpu,
            ram_mb: ram,
        };

        let static_dir = std::env::var("GRADER_STATIC_DIR")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("static"));
        let problems_dir = std::env::var("GRADER_PROBLEMS_DIR")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("problems"));

        Ok(Self {
            db,
            catalog,
            session_secret,
            frontend_url,
            cors_origins,
            trusted_origins,
            trusted_proxy_nets,
            cookie_secure,
            cookie_samesite,
            dev_mode,
            admin_emails,
            google_client_id: std::env::var("GOOGLE_CLIENT_ID").unwrap_or_default(),
            google_client_secret: std::env::var("GOOGLE_CLIENT_SECRET").unwrap_or_default(),
            google_redirect_uri: std::env::var("GOOGLE_REDIRECT_URI").unwrap_or_default(),
            supabase_auth_key: std::env::var("SUPABASE_AUTH_KEY").unwrap_or_default(),
            role,
            queue_mode,
            problem_source: p_source,
            queue_max,
            overall_timeout_s,
            settings,
            judge_workers,
            reserve_mb,
            per_job_mb,
            fleet_status_file: std::env::var("GRADER_FLEET_STATUS_FILE").unwrap_or_default(),
            static_dir,
            problems_dir,
            boot_time: Instant::now(),
            build_sha256: format!("rust-{}", GRADER_VERSION),
            rate_limiter: Arc::new(RateLimiter::default()),
            profile_name_cache: Arc::new(Mutex::new(HashMap::new())),
            contest_cache: Arc::new(RwLock::new(ContestCache::default())),
            stats_cache: Arc::new(RwLock::new(None)),
            local_jobs: Arc::new(Mutex::new(HashMap::new())),
            local_active: Arc::new(Mutex::new(HashMap::new())),
            local_queue_tx,
        })
    }

    pub async fn verify_session_rpc(
        &self,
        token: &str,
        mode: &str,
        previous: &[String],
    ) -> Result<Option<VerifiedUser>> {
        let hashed = session_hash(token);
        if hashed.is_empty() {
            return Ok(None);
        }
        let Some(ref db) = self.db else {
            anyhow::bail!("identity service unavailable");
        };
        let res = db
            .rpc(
                "auth_session_identity",
                json!({
                    "p_token_hash": hashed,
                    "p_mode": mode,
                    "p_previous": previous,
                }),
            )
            .await?;
        if res.get("valid").and_then(|v| v.as_bool()) != Some(true) {
            return Ok(None);
        }
        let db_admin = res
            .get("db_admin")
            .and_then(|v| v.as_bool())
            .ok_or_else(|| anyhow::anyhow!("missing db_admin"))?;
        let user = res
            .get("user")
            .and_then(|v| v.as_object())
            .ok_or_else(|| anyhow::anyhow!("missing user"))?;
        let auth_version = user
            .get("auth_version")
            .and_then(|v| v.as_i64())
            .filter(|&v| v >= 1)
            .ok_or_else(|| anyhow::anyhow!("invalid auth_version"))?;
        let raw_email = user.get("email").and_then(|v| v.as_str()).unwrap_or("");
        let email = normalize_email(raw_email).map_err(|_| anyhow::anyhow!("bad email"))?;
        let name = user
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&email)
            .to_string();
        let picture = user
            .get("picture")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let provider = user
            .get("provider")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        // A password session created before an account was promoted must
        // not become an administrator session, including remembered logins.
        if provider == "password" && (db_admin || self.admin_emails.contains(&norm_email(&email))) {
            return Ok(None);
        }
        Ok(Some(VerifiedUser {
            email,
            name,
            picture,
            provider,
            auth_version,
            db_admin,
        }))
    }

    pub async fn is_admin_email(&self, email: &str, request_user: Option<&VerifiedUser>) -> bool {
        let value = norm_email(email);
        if value.is_empty() {
            return false;
        }
        if self.admin_emails.contains(&value) {
            return true;
        }
        if let Some(ru) = request_user {
            if ru.email == value {
                return ru.db_admin;
            }
        }
        let Some(ref db) = self.db else {
            return false;
        };
        let q = SelectQuery::new("email").eq("email", &value).limit(1);
        match db.select("admins", q).await {
            Ok(res) => res
                .data
                .iter()
                .any(|r| r.get("email").and_then(|v| v.as_str()) == Some(value.as_str())),
            Err(_) => false,
        }
    }

    pub async fn profile_display_name(&self, email: &str, fallback: &str) -> String {
        if !email.is_empty() {
            let cache = self.profile_name_cache.lock().unwrap();
            if let Some((name, at)) = cache.get(email) {
                if at.elapsed() < Duration::from_secs(60) {
                    return name.clone();
                }
            }
        }
        let mut name: String = fallback.chars().take(50).collect();
        if let Some(ref db) = self.db {
            if !email.is_empty() {
                let q = SelectQuery::new("display_name")
                    .eq("user_email", email)
                    .limit(1);
                if let Ok(res) = db.select("profiles", q).await {
                    if let Some(dn) = res
                        .data
                        .first()
                        .and_then(|r| r.get("display_name"))
                        .and_then(|v| v.as_str())
                    {
                        let trimmed = dn.trim();
                        if !trimmed.is_empty() {
                            name = trimmed.chars().take(50).collect();
                        }
                    }
                }
            }
        }
        if !email.is_empty() {
            let mut cache = self.profile_name_cache.lock().unwrap();
            if cache.len() >= 2048 {
                if let Some(k) = cache.keys().next().cloned() {
                    cache.remove(&k);
                }
            }
            cache.insert(email.to_string(), (name.clone(), Instant::now()));
        }
        name
    }

    pub async fn all_contest_rows(&self) -> Result<Vec<Value>> {
        let Some(ref db) = self.db else {
            return Ok(Vec::new());
        };
        let mut rows = Vec::new();
        let mut offset = 0usize;
        let page = 500usize;
        for _ in 0..1000 {
            let requested = page.min(10_001 - offset);
            let q = SelectQuery::new("*")
                .order("starts_at", true)
                .order("id", true)
                .range(offset, offset + requested - 1);
            let res = db.select("contests", q).await?;
            let batch = res.data;
            if batch.is_empty() {
                return Ok(rows);
            }
            offset += batch.len();
            rows.extend(batch);
            if offset > 10_000 {
                break;
            }
        }
        anyhow::bail!("contest policy exceeds pagination budget")
    }

    pub async fn contest_policy_rows(&self, fresh: bool) -> Result<Vec<Value>, String> {
        if !fresh {
            let cc = self.contest_cache.read().unwrap();
            if let Some(at) = cc.fetched_at {
                if at.elapsed() < Duration::from_secs(20) {
                    return Ok(cc.rows.clone());
                }
            }
        }
        match self.all_contest_rows().await {
            Ok(rows) => {
                if !fresh {
                    let mut all_pids = HashSet::new();
                    let mut hidden_pids = HashSet::new();
                    for row in &rows {
                        let hide = row
                            .get("hide_from_tasks")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(true);
                        if let Some(arr) = row.get("problems").and_then(|v| v.as_array()) {
                            for x in arr {
                                let tok = x
                                    .as_str()
                                    .map(String::from)
                                    .or_else(|| x.as_i64().map(|n| n.to_string()))
                                    .unwrap_or_default();
                                let pid = self.catalog.resolve(&tok);
                                if !pid.is_empty() {
                                    all_pids.insert(pid.clone());
                                    if hide {
                                        hidden_pids.insert(pid);
                                    }
                                }
                            }
                        }
                    }
                    let mut cc = self.contest_cache.write().unwrap();
                    cc.fetched_at = Some(Instant::now());
                    cc.rows = rows.clone();
                    cc.all_pids = all_pids;
                    cc.hidden_pids = hidden_pids;
                }
                Ok(rows)
            }
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("42P01") || msg.contains("PGRST205") || msg.contains("does not exist") {
                    return Ok(Vec::new());
                }
                Err("contest policy unavailable".into())
            }
        }
    }

    pub async fn hidden_pids(&self) -> Result<HashSet<String>, String> {
        let _ = self.contest_policy_rows(false).await?;
        let mut hidden = self.contest_cache.read().unwrap().hidden_pids.clone();
        for (pid, p) in self.catalog.all_problems() {
            if p.hidden || !p.is_published {
                hidden.insert(pid);
            }
        }
        Ok(hidden)
    }

    pub async fn contest_problem_sets(&self) -> Result<(HashSet<String>, HashSet<String>), String> {
        let _ = self.contest_policy_rows(false).await?;
        let cc = self.contest_cache.read().unwrap();
        Ok((cc.all_pids.clone(), cc.hidden_pids.clone()))
    }

    pub async fn visible_to(&self, pid: &str, email: &str, req_user: Option<&VerifiedUser>) -> bool {
        let resolved = self.catalog.resolve(pid);
        let all = self.catalog.all_problems();
        let Some(prob) = all.get(&resolved) else {
            return false;
        };
        if self.is_admin_email(email, req_user).await {
            return true;
        }
        if !prob.is_published {
            return false;
        }
        let hidden = self.hidden_pids().await.unwrap_or_default();
        if !hidden.contains(&resolved) {
            return true;
        }
        if let Ok(rows) = self.contest_policy_rows(false).await {
            for row in rows {
                let has = row
                    .get("problems")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter().any(|x| {
                            let tok = x
                                .as_str()
                                .map(String::from)
                                .or_else(|| x.as_i64().map(|n| n.to_string()))
                                .unwrap_or_default();
                            self.catalog.resolve(&tok) == resolved
                        })
                    })
                    .unwrap_or(false);
                if has && contest_started(&row) {
                    return true;
                }
            }
        }
        false
    }

    pub async fn make_disclosure(
        &self,
        fresh_contests: bool,
        extra_admins: HashSet<String>,
    ) -> SubmissionDisclosure<SnapshotDisclosureSource> {
        let contests = self.contest_policy_rows(false).await.unwrap_or_default();
        let peer_contests = if fresh_contests {
            self.contest_policy_rows(true).await
        } else {
            Ok(contests.clone())
        };
        let problems = self.catalog.all_problems();
        SnapshotDisclosureSource::build(
            contests,
            peer_contests,
            problems,
            Arc::clone(&self.catalog),
            self.admin_emails.union(&extra_admins).cloned().collect(),
        )
    }

    pub fn worker_fleet(&self) -> Value {
        if !self.fleet_status_file.is_empty() {
            return read_snapshot(std::path::Path::new(&self.fleet_status_file), None);
        }
        json!({
            "status": "ok",
            "scope": "local",
            "workers": self.judge_workers,
            "active_workers": self.judge_workers,
            "configured_workers": self.judge_workers,
            "nodes": [],
        })
    }

    pub fn host_limits(&self) -> Value {
        let fleet = self.worker_fleet();
        let be = file_backend().unwrap_or_else(|_| "supabase".into());
        json!({
            "cpu_quota": self.settings.cpu_quota,
            "host_memory_mb": self.settings.ram_mb,
            "judge_workers": fleet["workers"],
            "local_judge_workers": self.judge_workers,
            "worker_scope": fleet["scope"],
            "worker_fleet": fleet,
            "judge_jobs": self.settings.judge_jobs,
            "memory_cap_mb": self.settings.memory_cap_mb,
            "queue_max": self.queue_max,
            "overall_timeout_s": self.overall_timeout_s,
            "sample_interval_ms": (newbie_grader::runner::sample_interval().as_secs_f64() * 1000.0 * 100.0).round() / 100.0,
            "compile_timeout_s": newbie_grader::runner::compile_timeout(),
            "queue_mode": self.queue_mode,
            "role": self.role,
            "problem_source": self.problem_source,
            "problem_file_storage": be,
            "problems_count": self.catalog.all_problems().len(),
            "reserve_memory_mb": self.reserve_mb,
            "memory_per_job_mb": self.per_job_mb,
            "mem_allowance": {
                "python": 2.5, "node": 2.5, "java": 3.0,
                "go": 1.0, "rust": 1.0, "c": 1.0, "cpp": 1.0,
            },
            "mem_headroom_mb": {
                "python": 64, "node": 96, "java": 512,
                "go": 0, "rust": 0, "c": 0, "cpp": 0,
            },
        })
    }

    pub fn bust_stats_cache(&self) {
        *self.stats_cache.write().unwrap() = None;
    }

    pub fn bust_contest_cache(&self) {
        self.contest_cache.write().unwrap().fetched_at = None;
    }
}

pub fn contest_window(contest: &Value) -> &'static str {
    let now = Utc::now();
    let parse = |key: &str| -> Option<DateTime<Utc>> {
        contest
            .get(key)
            .and_then(|v| v.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc))
    };
    let (Some(start), Some(end)) = (parse("starts_at"), parse("ends_at")) else {
        return "ended";
    };
    if now < start {
        "upcoming"
    } else if now > end {
        "ended"
    } else {
        "running"
    }
}

pub fn contest_started(contest: &Value) -> bool {
    if !contest_times_valid(contest) {
        return false;
    }
    matches!(contest_window(contest), "running" | "ended")
}

pub struct SnapshotDisclosureSource {
    contests_rows: Vec<Value>,
    peer_contests_res: Result<Vec<Value>, String>,
    problems: HashMap<String, Problem>,
    catalog: Arc<ProblemCatalog>,
    admins: HashSet<String>,
}

impl SnapshotDisclosureSource {
    pub fn build(
        contests_rows: Vec<Value>,
        peer_contests_res: Result<Vec<Value>, String>,
        problems: HashMap<String, Problem>,
        catalog: Arc<ProblemCatalog>,
        admins: HashSet<String>,
    ) -> SubmissionDisclosure<Self> {
        SubmissionDisclosure::new(Self {
            contests_rows,
            peer_contests_res,
            problems,
            catalog,
            admins,
        })
    }
}

impl DisclosureSource for SnapshotDisclosureSource {
    fn contests(&self) -> Result<Vec<Value>> {
        Ok(self.contests_rows.clone())
    }
    fn peer_contests(&self) -> Result<Vec<Value>> {
        match &self.peer_contests_res {
            Ok(v) => Ok(v.clone()),
            Err(e) => anyhow::bail!("{}", e),
        }
    }
    fn publication(&self, pid: &str) -> Result<Option<PublicationInfo>> {
        Ok(self.problems.get(pid).map(|p| PublicationInfo {
            is_published: p.is_published,
            hidden: p.hidden,
        }))
    }
    fn sample_names(&self, pid: &str) -> HashSet<String> {
        self.problems
            .get(pid)
            .map(|p| p.sample_names().into_iter().collect())
            .unwrap_or_default()
    }
    fn resolve_pid(&self, token: &str) -> String {
        self.catalog.resolve(token)
    }
    fn is_admin(&self, email: &str) -> bool {
        self.admins.contains(&norm_email(email))
    }
    fn contest(&self, cid: &str) -> Result<Option<Value>> {
        Ok(self
            .contests_rows
            .iter()
            .find(|r| r.get("id").and_then(|v| v.as_str()) == Some(cid))
            .cloned())
    }
}

pub fn map_problem_err(e: ProblemError) -> (axum::http::StatusCode, axum::Json<Value>) {
    match e {
        ProblemError::NotFound(m) => (axum::http::StatusCode::NOT_FOUND, axum::Json(json!({"detail": m}))),
        ProblemError::Unavailable(_) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"detail": "problem store unavailable"})),
        ),
    }
}

pub fn db_err_response(e: anyhow::Error) -> (axum::http::StatusCode, axum::Json<Value>) {
    eprintln!("[web] database error: {}", e);
    (
        axum::http::StatusCode::BAD_GATEWAY,
        axum::Json(json!({"detail": "database service unavailable"})),
    )
}

#[allow(dead_code)]
fn _keep_filter(_: Filter) {}
