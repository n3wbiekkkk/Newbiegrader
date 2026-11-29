use clap::Parser;
use newbie_db::{DatabaseClient, DatabaseRole, SupabaseClient};
use newbie_ops::{
    check_message, check_scope, compute_route_transitions, load_env_file, worker_units_from_env,
    CheckResult,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const API_BASE: &str = "http://127.0.0.1:8000";
const EXPECTED_PROBLEMS: i64 = 100;
const BACKUP_MAX_AGE_H: f64 = 30.0;

#[derive(Parser)]
#[command(name = "newbie-alert", about = "Health watchdog for Newbiegrader host")]
struct Cli {
    #[arg(long, default_value = "/etc/newbiegrader/alert-webhook")]
    webhook_file: PathBuf,
    #[arg(long, default_value = "/var/lib/newbiegrader/alert-state.json")]
    state_file: PathBuf,
    #[arg(long)]
    check_only: bool,
    #[arg(long)]
    dry_run: bool,
    #[arg(long, default_value = "")]
    label: String,
}

fn service_state(unit: &str) -> String {
    Command::new("systemctl")
        .args(["is-active", unit])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|_| "unknown".into())
}

fn journal_hits(minutes: u32) -> usize {
    let Ok(units) = worker_units_from_env() else {
        return 1;
    };
    let mut args = vec![
        "--since".to_string(),
        format!("-{}min", minutes),
        "--no-pager".to_string(),
        "-o".to_string(),
        "cat".to_string(),
        "-u".to_string(),
        "newbiegrader-api.service".to_string(),
    ];
    for u in units {
        args.push("-u".into());
        args.push(u);
    }
    let Ok(out) = Command::new("journalctl").args(&args).output() else {
        return 0;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .filter(|l| {
            l.contains("Traceback")
                || l.contains("FATAL:")
                || l.contains("worker unavailable:")
                || l.contains("email verification provider")
        })
        .count()
}

fn disk_free_gb(path: &Path) -> Result<f64, String> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c = CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut vfs) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let free = (vfs.f_bavail as f64) * (vfs.f_frsize as f64) / (1024.0 * 1024.0 * 1024.0);
        Ok((free * 100.0).round() / 100.0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(100.0)
    }
}

fn backup_age_hours(marker: &Path) -> Option<f64> {
    let raw = fs::read_to_string(marker).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stamp = chrono::DateTime::parse_from_rfc3339(trimmed).ok()?;
    let age_s = (chrono::Utc::now() - stamp.with_timezone(&chrono::Utc)).num_seconds() as f64;
    Some(((age_s / 3600.0).max(0.0) * 100.0).round() / 100.0)
}

fn retention_health() -> (bool, String) {
    let timer_state = service_state("newbiegrader-account-retention.timer");
    let out = Command::new("systemctl")
        .args([
            "show",
            "newbiegrader-account-retention.service",
            "-p",
            "Result",
            "-p",
            "ExecMainStatus",
            "-p",
            "ExecMainExitTimestamp",
        ])
        .output();
    let Ok(o) = out else {
        return (false, "maintenance status unavailable".into());
    };
    let text = String::from_utf8_lossy(&o.stdout);
    let mut kv = HashMap::new();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            kv.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    let result = kv.get("Result").cloned().unwrap_or_default();
    let exit = kv.get("ExecMainStatus").cloned().unwrap_or_default();
    let ok = timer_state == "active" && result == "success" && exit == "0";
    (
        ok,
        format!("timer={} result={} exit={}", timer_state, result, exit),
    )
}

async fn collect_checks() -> Vec<CheckResult> {
    let mut checks = Vec::new();
    let http = reqwest::Client::builder()
        .use_rustls_tls()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();

    // 1. API health
    match http.get(format!("{}/api/health", API_BASE)).send().await {
        Ok(r) => match r.json::<Value>().await {
            Ok(v) => {
                let ok_flag = v.get("ok").and_then(|x| x.as_bool()) == Some(true);
                let count = v.get("count").and_then(|x| x.as_i64()).unwrap_or(-1);
                checks.push(CheckResult {
                    name: "api health".into(),
                    ok: ok_flag && count == EXPECTED_PROBLEMS,
                    detail: format!("ok={} count={}", ok_flag, count),
                });
            }
            Err(e) => checks.push(CheckResult {
                name: "api health".into(),
                ok: false,
                detail: e.to_string(),
            }),
        },
        Err(e) => checks.push(CheckResult {
            name: "api health".into(),
            ok: false,
            detail: e.to_string(),
        }),
    }

    // 2. API role & queue
    match http.get(format!("{}/api/version", API_BASE)).send().await {
        Ok(r) => match r.json::<Value>().await {
            Ok(v) => {
                let sys = v.get("system").cloned().unwrap_or(Value::Null);
                let role = sys.get("role").and_then(|x| x.as_str()).unwrap_or("");
                let qmode = sys.get("queue_mode").and_then(|x| x.as_str()).unwrap_or("");
                let workers = sys.get("judge_workers").and_then(|x| x.as_i64()).unwrap_or(0);
                checks.push(CheckResult {
                    name: "api role and queue".into(),
                    ok: role == "api" && qmode == "database",
                    detail: format!("role={} queue={} workers={}", role, qmode, workers),
                });
            }
            Err(e) => checks.push(CheckResult {
                name: "api role and queue".into(),
                ok: false,
                detail: e.to_string(),
            }),
        },
        Err(e) => checks.push(CheckResult {
            name: "api role and queue".into(),
            ok: false,
            detail: e.to_string(),
        }),
    }

    // 3. Judge worker units
    match worker_units_from_env() {
        Ok(units) => {
            let states: Vec<(String, String)> = units
                .iter()
                .map(|u| (u.clone(), service_state(u)))
                .collect();
            let all_active = states.iter().all(|(_, s)| s == "active");
            let detail = states
                .iter()
                .map(|(u, s)| format!("{}={}", u, s))
                .collect::<Vec<_>>()
                .join(", ");
            checks.push(CheckResult {
                name: "judge worker".into(),
                ok: all_active,
                detail,
            });
        }
        Err(e) => checks.push(CheckResult {
            name: "judge worker".into(),
            ok: false,
            detail: e.to_string(),
        }),
    }

    // 4. Cloudflare tunnel
    let tunnel = service_state("newbiegrader-tunnel.service");
    checks.push(CheckResult {
        name: "cloudflare tunnel".into(),
        ok: tunnel == "active",
        detail: format!("ActiveState={}", tunnel),
    });

    // 5. Durable queue
    let api_env = load_env_file(Path::new("/etc/newbiegrader/api.env"));
    let sb_url = api_env
        .get("SUPABASE_URL")
        .cloned()
        .or_else(|| std::env::var("SUPABASE_URL").ok())
        .unwrap_or_default();
    let sb_key = api_env
        .get("SUPABASE_KEY")
        .cloned()
        .or_else(|| std::env::var("SUPABASE_KEY").ok())
        .unwrap_or_default();
    match SupabaseClient::new(&sb_url, &sb_key, DatabaseRole::Api) {
        Ok(client) => match client.rpc("judge_queue_diagnostics", json!({})).await {
            Ok(d) => {
                let q = d.get("queued").and_then(|v| v.as_i64()).unwrap_or(0);
                let r = d.get("running").and_then(|v| v.as_i64()).unwrap_or(0);
                checks.push(CheckResult {
                    name: "durable queue".into(),
                    ok: true,
                    detail: format!("queued={} running={}", q, r),
                });
            }
            Err(e) => checks.push(CheckResult {
                name: "durable queue".into(),
                ok: false,
                detail: e.to_string(),
            }),
        },
        Err(e) => checks.push(CheckResult {
            name: "durable queue".into(),
            ok: false,
            detail: e.to_string(),
        }),
    }

    // 6. Disk space
    match disk_free_gb(Path::new("/var/lib/newbiegrader")) {
        Ok(gb) => checks.push(CheckResult {
            name: "disk space".into(),
            ok: gb >= 2.0,
            detail: format!("{} GB free on /var/lib/newbiegrader", gb),
        }),
        Err(e) => checks.push(CheckResult {
            name: "disk space".into(),
            ok: false,
            detail: e,
        }),
    }

    // 7. Backup freshness
    match backup_age_hours(Path::new("/var/lib/newbiegrader/last-backup")) {
        Some(age) => checks.push(CheckResult {
            name: "backup freshness".into(),
            ok: age <= BACKUP_MAX_AGE_H,
            detail: format!("last backup {}h ago (limit {}h)", age, BACKUP_MAX_AGE_H),
        }),
        None => checks.push(CheckResult {
            name: "backup freshness".into(),
            ok: false,
            detail: "no successful backup recorded".into(),
        }),
    }

    // 8. Account retention
    let (ret_ok, ret_det) = retention_health();
    checks.push(CheckResult {
        name: "account retention".into(),
        ok: ret_ok,
        detail: ret_det,
    });

    // 9. Journal errors
    let hits = journal_hits(60);
    checks.push(CheckResult {
        name: "journal errors".into(),
        ok: hits == 0,
        detail: format!("{} error lines in the last hour", hits),
    });

    // 10. Public HTTPS
    let pub_url = std::env::var("NEWBIEGRADER_PUBLIC_URL").unwrap_or_default();
    if !pub_url.trim().is_empty() {
        let endpoint = format!("{}/api/auth/me", pub_url.trim().trim_end_matches('/'));
        match http.get(&endpoint).send().await {
            Ok(r) if r.status().is_success() => match r.json::<Value>().await {
                Ok(v) if v.get("user") == Some(&Value::Null) => checks.push(CheckResult {
                    name: "public HTTPS".into(),
                    ok: true,
                    detail: "anonymous identity reachable through public transport".into(),
                }),
                _ => checks.push(CheckResult {
                    name: "public HTTPS".into(),
                    ok: false,
                    detail: "unexpected public identity response".into(),
                }),
            },
            _ => checks.push(CheckResult {
                name: "public HTTPS".into(),
                ok: false,
                detail: "public transport unavailable".into(),
            }),
        }
    }

    checks
}

fn format_alert_message(host_label: &str, failing: &[CheckResult]) -> String {
    let now_bkk = chrono::Utc::now() + chrono::Duration::hours(7);
    let stamp = now_bkk.format("%d/%m/%Y %H:%M:%S (เวลาไทย)");
    if failing.is_empty() {
        return format!(
            "🟢 **Newbiegrader · ระบบกลับมาปกติ**\n🖥️ **เครื่อง:** {}\n\n✅ ทุกบริการหลักพร้อมใช้งาน\n\n🕒 {}",
            host_label, stamp
        );
    }
    let mut lines = vec![
        format!("🔴 **Newbiegrader · พบปัญหา {} รายการ**", failing.len()),
        format!("🖥️ **เครื่อง:** {}\n", host_label),
    ];
    for c in failing.iter().take(6) {
        let (title, impact, action) = check_message(&c.name);
        lines.push(format!(
            "❌ **{}**\nผลกระทบ: {}\nแนะนำ: {}\n",
            title, impact, action
        ));
    }
    lines.push(format!("🕒 {}", stamp));
    lines.join("\n")
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let checks = collect_checks().await;
    for c in &checks {
        let tag = if c.ok { "ok  " } else { "FAIL" };
        println!("{} {}: {}", tag, c.name, c.detail);
    }
    let any_failed = checks.iter().any(|c| !c.ok);
    if cli.check_only {
        std::process::exit(if any_failed { 1 } else { 0 });
    }

    let host_label = if !cli.label.is_empty() {
        cli.label.clone()
    } else {
        fs::read_to_string("/etc/hostname")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "newbie".into())
    };

    let state_val: Value = fs::read_to_string(&cli.state_file)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({"routes": {}}));
    let mut routes_map = state_val
        .get("routes")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    let mut payloads = Vec::new();
    for route in ["newbiegrader", "homeserver"] {
        let route_checks: Vec<CheckResult> = checks
            .iter()
            .filter(|c| check_scope(&c.name) == route)
            .cloned()
            .collect();
        let prev_broken: HashSet<String> = routes_map
            .get(route)
            .and_then(|r| r.get("broken"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let (now_broken, newly, recovered) = compute_route_transitions(&route_checks, &prev_broken);
        if !newly.is_empty() || (!recovered.is_empty() && now_broken.is_empty()) {
            let failing: Vec<CheckResult> = route_checks.into_iter().filter(|c| !c.ok).collect();
            let text = format_alert_message(&host_label, &failing);
            payloads.push((route.to_string(), failing.len(), text));
        }
        routes_map.insert(
            route.into(),
            json!({
                "broken": now_broken.into_iter().collect::<Vec<_>>(),
                "notified": false,
            }),
        );
    }

    if cli.dry_run {
        for (route, cnt, text) in payloads {
            println!("{}", json!({"route": route, "failing": cnt, "text": text}));
        }
        return;
    }

    if !payloads.is_empty() && cli.webhook_file.is_file() {
        if let Ok(raw_cfg) = fs::read_to_string(&cli.webhook_file) {
            if let Ok(cfg) = serde_json::from_str::<Value>(&raw_cfg) {
                let http = reqwest::Client::builder()
                    .use_rustls_tls()
                    .timeout(Duration::from_secs(10))
                    .build()
                    .unwrap();
                for (route, cnt, text) in payloads {
                    if let Some(url) = cfg
                        .get("routes")
                        .and_then(|r| r.get(&route))
                        .and_then(|v| v.as_str())
                        .or_else(|| cfg.get(&route).and_then(|v| v.as_str()))
                    {
                        if let Ok(resp) = http.post(url).json(&json!({"content": text})).send().await {
                            if resp.status().is_success() {
                                println!("alert sent ({}, {} failing check(s))", route, cnt);
                            }
                        }
                    }
                }
            }
        }
    }

    let _ = fs::write(
        &cli.state_file,
        serde_json::to_string(&json!({"routes": routes_map})).unwrap_or_default(),
    );
    let _ = SystemTime::now().duration_since(UNIX_EPOCH);
    if any_failed {
        std::process::exit(1);
    }
}
