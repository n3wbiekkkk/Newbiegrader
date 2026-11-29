use anyhow::{bail, Result};
use futures_util::{SinkExt, StreamExt};
use newbie_ops::{resolve_discord_credential_path_from, worker_units_from_env};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message;

fn resolve_credential_path() -> PathBuf {
    let cred_dir = std::env::var("CREDENTIALS_DIRECTORY").ok();
    let bot_file = std::env::var("NEWBIEGRADER_DISCORD_BOT_FILE").ok();
    resolve_discord_credential_path_from(cred_dir.as_deref(), bot_file.as_deref())
}

fn read_token(path: &Path) -> Result<String> {
    let txt = fs::read_to_string(path)?;
    let val: Value = serde_json::from_str(&txt)?;
    let tok = val
        .get("token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if tok.is_empty() || tok.chars().any(|c| c.is_whitespace()) {
        bail!("Discord bot credential is missing or invalid");
    }
    Ok(tok)
}

async fn health_ok(http: &reqwest::Client, public_url: &str, units: &[String]) -> bool {
    if units.is_empty() {
        return false;
    }
    let mut check_units = units.to_vec();
    check_units.push("newbiegrader-api.service".into());
    check_units.push("newbiegrader-tunnel.service".into());
    for u in &check_units {
        let Ok(out) = Command::new("systemctl").args(["is-active", u]).output() else {
            return false;
        };
        if !out.status.success() || String::from_utf8_lossy(&out.stdout).trim() != "active" {
            return false;
        }
    }

    let Ok(local_resp) = http.get("http://127.0.0.1:8000/api/health").send().await else {
        return false;
    };
    if !local_resp.status().is_success() {
        return false;
    }
    let Ok(local_v) = local_resp.json::<Value>().await else {
        return false;
    };
    let count = local_v.get("count").and_then(|v| v.as_i64()).unwrap_or(0);
    if local_v.get("ok").and_then(|v| v.as_bool()) != Some(true) || count <= 0 {
        return false;
    }

    let endpoint = format!("{}/api/auth/me", public_url.trim_end_matches('/'));
    let Ok(resp) = http.get(&endpoint).send().await else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    let Ok(v) = resp.json::<Value>().await else {
        return false;
    };
    v.get("user") == Some(&Value::Null)
}

fn presence_payload(online: bool) -> Value {
    json!({
        "since": null,
        "activities": if online {
            json!([{"name": "Newbiegrader website", "type": 3}])
        } else {
            json!([])
        },
        "status": if online { "online" } else { "invisible" },
        "afk": false,
    })
}

struct GatewayState {
    session_id: Option<String>,
    resume_url: Option<String>,
    seq: Option<u64>,
    last_identify: Option<Instant>,
}

enum ConnOutcome {
    Reconnect,
    Fatal(String),
}

async fn run_connection(
    ws_url: &str,
    token: &str,
    http: &reqwest::Client,
    public_url: &str,
    units: &[String],
    state: &mut GatewayState,
) -> ConnOutcome {
    let Ok((mut ws, _)) = tokio_tungstenite::connect_async(ws_url).await else {
        return ConnOutcome::Reconnect;
    };

    let mut hb_interval_ms = 41250u64;
    match tokio::time::timeout(Duration::from_secs(15), ws.next()).await {
        Ok(Some(Ok(Message::Text(hello_txt)))) => {
            if let Ok(v) = serde_json::from_str::<Value>(&hello_txt) {
                if v.get("op").and_then(|x| x.as_u64()) != Some(10) {
                    return ConnOutcome::Reconnect;
                }
                if let Some(iv) = v["d"]["heartbeat_interval"].as_u64() {
                    if (10..=120_000).contains(&iv) {
                        hb_interval_ms = iv;
                    }
                }
            }
        }
        _ => return ConnOutcome::Reconnect,
    }

    let online = health_ok(http, public_url, units).await;
    if let (Some(sess_id), Some(seq)) = (state.session_id.as_ref(), state.seq) {
        let resume = json!({
            "op": 6,
            "d": {
                "token": token,
                "session_id": sess_id,
                "seq": seq,
            }
        });
        if ws.send(Message::Text(resume.to_string())).await.is_err() {
            return ConnOutcome::Reconnect;
        }
    } else {
        if let Some(last) = state.last_identify {
            let elapsed = last.elapsed();
            if elapsed < Duration::from_secs(180) {
                tokio::time::sleep(Duration::from_secs(180) - elapsed).await;
            }
        }
        state.last_identify = Some(Instant::now());
        let identify = json!({
            "op": 2,
            "d": {
                "token": token,
                "intents": 0,
                "properties": {"os": "linux", "browser": "newbiegrader", "device": "newbiegrader"},
                "presence": presence_payload(online),
            }
        });
        if ws.send(Message::Text(identify.to_string())).await.is_err() {
            return ConnOutcome::Reconnect;
        }
    }

    let connected_at = Instant::now();
    let mut hb_tick = tokio::time::interval(Duration::from_millis(hb_interval_ms));
    let mut check_tick = tokio::time::interval(Duration::from_secs(30));
    let mut acknowledged = true;
    let mut ready = false;

    loop {
        tokio::select! {
            _ = hb_tick.tick() => {
                if !acknowledged {
                    return ConnOutcome::Reconnect;
                }
                acknowledged = false;
                let hb = json!({"op": 1, "d": state.seq});
                if ws.send(Message::Text(hb.to_string())).await.is_err() {
                    return ConnOutcome::Reconnect;
                }
            }
            _ = check_tick.tick(), if ready => {
                let ok = health_ok(http, public_url, units).await;
                let update = json!({
                    "op": 3,
                    "d": presence_payload(ok),
                });
                if ws.send(Message::Text(update.to_string())).await.is_err() {
                    return ConnOutcome::Reconnect;
                }
            }
            msg = ws.next() => {
                match msg {
                    Some(Ok(Message::Text(txt))) => {
                        let Ok(v) = serde_json::from_str::<Value>(&txt) else {
                            continue;
                        };
                        if let Some(s) = v.get("s").and_then(|x| x.as_u64()) {
                            state.seq = Some(s);
                        }
                        match v.get("op").and_then(|x| x.as_u64()) {
                            Some(11) => {
                                acknowledged = true;
                            }
                            Some(1) => {
                                let hb = json!({"op": 1, "d": state.seq});
                                if ws.send(Message::Text(hb.to_string())).await.is_err() {
                                    return ConnOutcome::Reconnect;
                                }
                            }
                            Some(7) => {
                                return ConnOutcome::Reconnect;
                            }
                            Some(9) => {
                                let resumable = v.get("d").and_then(|x| x.as_bool()).unwrap_or(false);
                                if !resumable {
                                    state.session_id = None;
                                    state.resume_url = None;
                                    state.seq = None;
                                }
                                tokio::time::sleep(Duration::from_secs(2)).await;
                                return ConnOutcome::Reconnect;
                            }
                            Some(0) => {
                                let ev = v.get("t").and_then(|x| x.as_str()).unwrap_or("");
                                if ev == "READY" || ev == "RESUMED" {
                                    if ev == "READY" {
                                        if let Some(sid) = v["d"]["session_id"].as_str() {
                                            state.session_id = Some(sid.to_string());
                                        }
                                        if let Some(rurl) = v["d"]["resume_gateway_url"].as_str() {
                                            state.resume_url = Some(rurl.to_string());
                                        }
                                    }
                                    ready = true;
                                    let ok = health_ok(http, public_url, units).await;
                                    let update = json!({"op": 3, "d": presence_payload(ok)});
                                    if ws.send(Message::Text(update.to_string())).await.is_err() {
                                        return ConnOutcome::Reconnect;
                                    }
                                    eprintln!("Discord gateway ready");
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        let code = frame.as_ref().map(|f| f.code.into());
                        if matches!(code, Some(4004 | 4010 | 4011 | 4012 | 4013 | 4014)) {
                            return ConnOutcome::Fatal(format!("Discord configuration rejected ({:?})", code));
                        }
                        if matches!(code, Some(4007 | 4009)) {
                            state.session_id = None;
                            state.resume_url = None;
                            state.seq = None;
                        }
                        if connected_at.elapsed() > Duration::from_secs(120) {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                        }
                        return ConnOutcome::Reconnect;
                    }
                    None | Some(Err(_)) => return ConnOutcome::Reconnect,
                    _ => {}
                }
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cred_path = resolve_credential_path();
    let public_url = std::env::var("NEWBIEGRADER_PUBLIC_URL")
        .unwrap_or_else(|_| "https://newbiegrader.pages.dev".into());
    let units = worker_units_from_env()?;
    let token = read_token(&cred_path)?;

    let http = reqwest::Client::builder()
        .use_rustls_tls()
        .timeout(Duration::from_secs(5))
        .build()?;

    let mut state = GatewayState {
        session_id: None,
        resume_url: None,
        seq: None,
        last_identify: None,
    };
    let mut backoff_secs = 2u64;

    loop {
        let mut ws_url = None;
        if state.session_id.is_some() {
            if let Some(ref resume_base) = state.resume_url {
                ws_url = Some(format!(
                    "{}/?v=10&encoding=json",
                    resume_base.trim_end_matches('/')
                ));
            }
        }
        if ws_url.is_none() {
            match http
                .get("https://discord.com/api/v10/gateway/bot")
                .header("Authorization", format!("Bot {}", token))
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    if let Ok(gw_resp) = resp.json::<Value>().await {
                        let base_gw = gw_resp
                            .get("url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("wss://gateway.discord.gg");
                        ws_url = Some(format!("{}/?v=10&encoding=json", base_gw.trim_end_matches('/')));
                    }
                }
                Ok(resp) if resp.status().as_u16() == 401 || resp.status().as_u16() == 403 => {
                    bail!("Discord credential rejected");
                }
                Ok(resp) if resp.status().as_u16() == 429 => {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    continue;
                }
                _ => {}
            }
        }

        if let Some(url) = ws_url {
            let started = Instant::now();
            match run_connection(&url, &token, &http, &public_url, &units, &mut state).await {
                ConnOutcome::Fatal(msg) => bail!("{}", msg),
                ConnOutcome::Reconnect => {
                    if started.elapsed() > Duration::from_secs(120) {
                        backoff_secs = 2;
                    }
                }
            }
        } else {
            eprintln!("Discord discovery unavailable; reconnect scheduled");
        }

        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        backoff_secs = (backoff_secs * 2).min(120);
    }
}
