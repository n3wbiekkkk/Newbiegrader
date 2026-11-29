use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;

use crate::Problem;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct HostSettings {
    pub memory_cap_mb: i64,
    pub judge_jobs: usize,
    pub cpu_quota: f64,
    pub ram_mb: i64,
}

impl Default for HostSettings {
    fn default() -> Self {
        let cpu = cpu_quota();
        let ram = ram_limit_mb();
        let cap = std::env::var("GRADER_MEMORY_CAP_MB")
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .filter(|&v| v > 0)
            .unwrap_or_else(|| (ram / 2).max(128).min(512));
        Self {
            memory_cap_mb: cap,
            judge_jobs: std::env::var("GRADER_JUDGE_JOBS")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|&v| v > 0)
                .unwrap_or(1),
            cpu_quota: cpu,
            ram_mb: ram,
        }
    }
}

pub fn cgroup_root() -> String {
    let raw = std::env::var("GRADER_CGROUP_ROOT").unwrap_or_else(|_| "/sys/fs/cgroup".to_string());
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        "/sys/fs/cgroup".to_string()
    } else {
        trimmed.to_string()
    }
}

fn read_first(path: &str) -> String {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

pub fn cpu_quota() -> f64 {
    let root = cgroup_root();
    let v2 = read_first(&format!("{}/cpu.max", root));
    let parts: Vec<&str> = v2.split_whitespace().collect();
    if parts.len() == 2 && parts[0] != "max" {
        if let (Ok(quota), Ok(period)) = (parts[0].parse::<f64>(), parts[1].parse::<f64>()) {
            if quota > 0.0 && period > 0.0 {
                return (quota / period).max(0.1);
            }
        }
    }
    if let (Ok(quota), Ok(period)) = (
        read_first(&format!("{}/cpu/cpu.cfs_quota_us", root)).parse::<f64>(),
        read_first(&format!("{}/cpu/cpu.cfs_period_us", root)).parse::<f64>(),
    ) {
        if quota > 0.0 && period > 0.0 {
            return (quota / period).max(0.1);
        }
    }
    std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0)
}

pub fn ram_limit_mb() -> i64 {
    let root = cgroup_root();
    let unlimited: i64 = 1_i64 << 62;
    for path in [
        format!("{}/memory.max", root),
        format!("{}/memory/memory.limit_in_bytes", root),
    ] {
        let raw = read_first(&path);
        if !raw.is_empty() && raw != "max" {
            if let Ok(val) = raw.parse::<i64>() {
                if val > 0 && val < unlimited {
                    return (val / (1024 * 1024)).max(64);
                }
            }
        }
    }
    #[cfg(unix)]
    {
        unsafe {
            let pages = libc::sysconf(libc::_SC_PHYS_PAGES);
            let page_size = libc::sysconf(libc::_SC_PAGE_SIZE);
            if pages > 0 && page_size > 0 {
                let mb = (pages as i128 * page_size as i128) / (1024 * 1024);
                return (mb as i64).max(64);
            }
        }
    }
    512
}

pub fn effective_limits(
    prob: Option<&Problem>,
    time_limit: f64,
    memory_mb: i64,
    settings: &HostSettings,
) -> (f64, i64, Value) {
    let eff = memory_mb.min(settings.memory_cap_mb);
    let limits = json!({
        "time_s": time_limit,
        "memory_mb": eff,
        "declared_mb": memory_mb,
        "capped": eff < memory_mb,
        "host_memory_mb": settings.ram_mb,
        "host_cpu": settings.cpu_quota,
        "problem": prob.map(|p| p.pid.as_str()).unwrap_or(""),
    });
    (time_limit, eff, limits)
}
