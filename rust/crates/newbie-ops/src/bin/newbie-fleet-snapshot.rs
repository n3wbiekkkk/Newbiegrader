use anyhow::Result;
use clap::Parser;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Parser)]
#[command(
    name = "newbie-fleet-snapshot",
    about = "Observe local worker & optional peer health"
)]
struct Cli {
    #[arg(long)]
    config: PathBuf,
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn local_node(cfg: &Value, now: f64) -> Value {
    let id = cfg.get("id").and_then(|v| v.as_str()).unwrap_or("newbie");
    let units: Vec<String> = cfg
        .get("units")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let mut active = 0usize;
    for u in &units {
        if let Ok(o) = Command::new("systemctl")
            .args(["show", u, "-p", "ActiveState", "-p", "MainPID"])
            .output()
        {
            let txt = String::from_utf8_lossy(&o.stdout);
            if txt.contains("ActiveState=active") && !txt.contains("MainPID=0") {
                active += 1;
            }
        }
    }
    let mut ready = active;
    if !units.is_empty() {
        let mut args = vec![
            "--since=-30sec".to_string(),
            "--no-pager".to_string(),
            "-o".to_string(),
            "cat".to_string(),
        ];
        for u in &units {
            args.push("-u".into());
            args.push(u.clone());
        }
        if let Ok(j) = Command::new("journalctl").args(&args).output() {
            if !j.status.success()
                || String::from_utf8_lossy(&j.stdout).contains("worker unavailable:")
            {
                ready = 0;
            }
        } else {
            ready = 0;
        }
    }
    json!({
        "id": id,
        "configured_workers": units.len(),
        "active_workers": active,
        "ready_workers": ready,
        "online": true,
        "checked_at": now,
    })
}

async fn peer_node(client: &reqwest::Client, peer: &Value, now: f64) -> Value {
    let id = peer.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let workers = peer.get("workers").and_then(|v| v.as_i64()).unwrap_or(0);
    let url = peer.get("url").and_then(|v| v.as_str()).unwrap_or("");
    let unavailable = json!({
        "id": id,
        "configured_workers": workers,
        "active_workers": 0,
        "ready_workers": 0,
        "online": false,
        "checked_at": now,
    });
    let Ok(resp) = client
        .get(url)
        .header("User-Agent", "Newbiegrader-fleet-observer/1")
        .send()
        .await
    else {
        return unavailable;
    };
    let Ok(raw) = resp.text().await else {
        return unavailable;
    };
    let label = format!("{{node=\"{}\"}}", id);
    let mut active = None;
    let mut ready = None;
    let mut stamp = None;
    for line in raw.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() == 2 && parts[0].ends_with(&label) {
            let key = &parts[0][..parts[0].len() - label.len()];
            if let Ok(v) = parts[1].parse::<f64>() {
                match key {
                    "newbiegrader_node_workers_active" => active = Some(v),
                    "newbiegrader_node_workers_ready" => ready = Some(v),
                    "newbiegrader_node_snapshot_seconds" => stamp = Some(v),
                    _ => {}
                }
            }
        }
    }
    let (Some(a), Some(r), Some(s)) = (active, ready, stamp) else {
        return unavailable;
    };
    if !a.is_finite()
        || !r.is_finite()
        || !s.is_finite()
        || !(-5.0..=45.0).contains(&(now - s))
        || !(0.0 <= r && r <= a && a <= workers as f64)
    {
        return unavailable;
    }
    json!({
        "id": id,
        "configured_workers": workers,
        "active_workers": a as i64,
        "ready_workers": r as i64,
        "online": true,
        "checked_at": s,
    })
}

fn atomic_write(path: &Path, content: &str, mode: u32) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = tempfile::Builder::new().prefix(".snapshot-").tempfile_in(parent)?;
    fs::write(tmp.path(), content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(mode))?;
    }
    let _ = mode;
    tmp.persist(path)?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg: Value = serde_json::from_str(&fs::read_to_string(&cli.config)?)?;
    let now = now_unix();
    let node = local_node(&cfg, now);
    let label = format!("{{node=\"{}\"}}", node["id"].as_str().unwrap_or("newbie"));
    let metrics = format!(
        "newbiegrader_node_workers_active{} {}\n\
         newbiegrader_node_workers_ready{} {}\n\
         newbiegrader_node_workers_configured{} {}\n\
         newbiegrader_node_snapshot_seconds{} {}\n",
        label,
        node["active_workers"],
        label,
        node["ready_workers"],
        label,
        node["configured_workers"],
        label,
        now
    );
    if let Some(mfile) = cfg.get("metrics_file").and_then(|v| v.as_str()) {
        atomic_write(Path::new(mfile), &metrics, 0o644)?;
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()?;
    let mut nodes = vec![node];
    if let Some(peers) = cfg.get("peers").and_then(|v| v.as_array()) {
        for p in peers {
            nodes.push(peer_node(&client, p, now).await);
        }
    }
    nodes.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let snapshot = json!({
        "schema": 1,
        "checked_at": now,
        "nodes": nodes,
    });
    if let Some(out_file) = cfg.get("output").and_then(|v| v.as_str()) {
        atomic_write(Path::new(out_file), &serde_json::to_string(&snapshot)?, 0o640)?;
    }
    println!(
        "{}",
        json!({
            "nodes": nodes.iter().map(|n| json!({
                "id": n["id"],
                "ready": n["ready_workers"],
                "online": n["online"],
            })).collect::<Vec<_>>()
        })
    );
    Ok(())
}
