use anyhow::{bail, Result};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_AGE_S: f64 = 45.0;
pub const MAX_BYTES: usize = 16384;

static NODE_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,47}$").expect("valid node id regex"));

fn now_unix_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn validate_snapshot(value: &Value, now: Option<f64>) -> Result<Value> {
    let now = now.unwrap_or_else(now_unix_s);
    let Some(obj) = value.as_object() else {
        bail!("invalid fleet schema");
    };
    if obj.get("schema").and_then(|v| v.as_i64()) != Some(1) {
        bail!("invalid fleet schema");
    }
    let checked = obj
        .get("checked_at")
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite())
        .ok_or_else(|| anyhow::anyhow!("stale fleet snapshot"))?;
    let age = now - checked;
    if !(-5.0..=MAX_AGE_S).contains(&age) {
        bail!("stale fleet snapshot");
    }
    let nodes = obj
        .get("nodes")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow::anyhow!("invalid fleet nodes"))?;
    if !(1..=16).contains(&nodes.len()) {
        bail!("invalid fleet nodes");
    }

    let mut result = Vec::with_capacity(nodes.len());
    let mut seen = HashSet::new();
    let mut sum_ready = 0i64;
    let mut sum_active = 0i64;
    let mut sum_configured = 0i64;

    for node in nodes {
        let Some(nobj) = node.as_object() else {
            bail!("invalid fleet node");
        };
        let name = nobj
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("invalid or duplicate node id"))?;
        if !NODE_ID_RE.is_match(name) || !seen.insert(name.to_string()) {
            bail!("invalid or duplicate node id");
        }
        let configured = nobj
            .get("configured_workers")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| anyhow::anyhow!("invalid fleet capacity"))?;
        let active = nobj
            .get("active_workers")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| anyhow::anyhow!("invalid fleet capacity"))?;
        let ready = nobj
            .get("ready_workers")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| anyhow::anyhow!("invalid fleet capacity"))?;
        if !(0 <= ready && ready <= active && active <= configured && configured <= 128) {
            bail!("invalid fleet capacity");
        }
        let online = nobj
            .get("online")
            .and_then(|v| v.as_bool())
            .ok_or_else(|| anyhow::anyhow!("invalid node health"))?;
        let sampled = nobj
            .get("checked_at")
            .and_then(|v| v.as_f64())
            .filter(|v| v.is_finite())
            .ok_or_else(|| anyhow::anyhow!("invalid node health"))?;
        let fresh = (-5.0..=MAX_AGE_S).contains(&(now - sampled));
        let healthy = online && fresh;
        let eff_active = if healthy { active } else { 0 };
        let eff_ready = if healthy { ready } else { 0 };
        sum_ready += eff_ready;
        sum_active += eff_active;
        sum_configured += configured;
        result.push(json!({
            "id": name,
            "online": healthy,
            "configured_workers": configured,
            "active_workers": eff_active,
            "ready_workers": eff_ready,
            "checked_at": sampled,
        }));
    }

    Ok(json!({
        "status": "ok",
        "scope": "fleet",
        "checked_at": checked,
        "workers": sum_ready,
        "active_workers": sum_active,
        "configured_workers": sum_configured,
        "nodes": result,
    }))
}

pub fn read_snapshot(path: &Path, now: Option<f64>) -> Value {
    match read_snapshot_inner(path, now) {
        Ok(v) => v,
        Err(_) => json!({
            "status": "unavailable",
            "scope": "fleet",
            "workers": null,
            "active_workers": null,
            "configured_workers": null,
            "nodes": [],
        }),
    }
}

fn read_snapshot_inner(path: &Path, now: Option<f64>) -> Result<Value> {
    #[cfg(unix)]
    let bytes = {
        use std::ffi::CString;
        use std::io::Read;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::io::FromRawFd;
        let c_path = CString::new(path.as_os_str().as_bytes())?;
        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            bail!("open failed");
        }
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        let meta = file.metadata()?;
        let euid = unsafe { libc::geteuid() };
        if !meta.is_file()
            || (meta.uid() != 0 && meta.uid() != euid)
            || (meta.mode() & 0o022) != 0
            || meta.nlink() != 1
            || meta.len() as usize > MAX_BYTES
        {
            bail!("unsafe fleet snapshot");
        }
        let mut buf = Vec::new();
        file.by_ref().take((MAX_BYTES + 1) as u64).read_to_end(&mut buf)?;
        if buf.len() > MAX_BYTES {
            bail!("oversized fleet snapshot");
        }
        buf
    };
    #[cfg(not(unix))]
    let bytes = {
        let data = std::fs::read(path)?;
        if data.len() > MAX_BYTES {
            bail!("oversized fleet snapshot");
        }
        data
    };
    let val: Value = serde_json::from_slice(&bytes)?;
    validate_snapshot(&val, now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_snapshot() {
        let now = 1000.0;
        let snap = json!({
            "schema": 1,
            "checked_at": 995.0,
            "nodes": [{
                "id": "homeserver",
                "configured_workers": 2,
                "active_workers": 2,
                "ready_workers": 1,
                "online": true,
                "checked_at": 995.0
            }]
        });
        let out = validate_snapshot(&snap, Some(now)).unwrap();
        assert_eq!(out["status"], "ok");
        assert_eq!(out["workers"], 1);
        assert_eq!(out["active_workers"], 2);
    }
}
