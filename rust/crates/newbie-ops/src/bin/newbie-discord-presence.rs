use anyhow::{bail, Result};
use futures_util::{SinkExt, StreamExt};
use newbie_ops::worker_units_from_env;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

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
    if v.get("user") != Some(&Value::Null) {
        return false;
    }
    for u in units {
        let Ok(out) = Command::new("systemctl").args(["is-active", u]).output() else {
            return false;
        };
        if String::from_utf8_lossy(&out.stdout).trim() != "active" {
            return false;
        }
    }
    true
}

#[tokio::main]
async fn main() -> Result<()> {
    let cred_path = std::env::var("NEWBIEGRADER_DISCORD_BOT_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/etc/newbiegrader/discord-bot.json"));
    let public_url = std::env::var("NEWBIEGRADER_PUBLIC_URL")
        .unwrap_or_else(|_| "https://newbiegrader.pages.dev".into());
    let units = worker_units_from_env()?;
    let token = read_token(&cred_path)?;

    let http = reqwest::Client::builder()
        .use_rustls_tls()
        .timeout(Duration::from_secs(5))
        .build()?;
    let gw_resp: Value = http
        .get("https://discord.com/api/v10/gateway/bot")
        .header("Authorization", format!("Bot {}", token))
        .send()
        .await?
        .json()
        .await?;
    let base_gw = gw_resp
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("wss://gateway.discord.gg");
    let gw_url = format!("{}/?v=10&encoding=json", base_gw.trim_end_matches('/'));

    let (mut ws, _) = tokio_tungstenite::connect_async(&gw_url).await?;
    let mut hb_interval_ms = 41250u64;
    if let Some(Ok(Message::Text(hello_txt))) = ws.next().await {
        if let Ok(v) = serde_json::from_str::<Value>(&hello_txt) {
            if let Some(iv) = v["d"]["heartbeat_interval"].as_u64() {
                hb_interval_ms = iv;
            }
        }
    }

    let online = health_ok(&http, &public_url, &units).await;
    let presence = json!({
        "since": null,
        "activities": if online {
            json!([{"name": "Newbiegrader website", "type": 3}])
        } else {
            json!([])
        },
        "status": if online { "online" } else { "invisible" },
        "afk": false,
    });
    let identify = json!({
        "op": 2,
        "d": {
            "token": token,
            "intents": 0,
            "properties": {"os": "linux", "browser": "newbiegrader", "device": "newbiegrader"},
            "presence": presence,
        }
    });
    ws.send(Message::Text(identify.to_string())).await?;

    let mut hb_tick = tokio::time::interval(Duration::from_millis(hb_interval_ms));
    let mut check_tick = tokio::time::interval(Duration::from_secs(30));
    let mut seq: Option<u64> = None;

    loop {
        tokio::select! {
            _ = hb_tick.tick() => {
                let hb = json!({"op": 1, "d": seq});
                if ws.send(Message::Text(hb.to_string())).await.is_err() {
                    break;
                }
            }
            _ = check_tick.tick() => {
                let ok = health_ok(&http, &public_url, &units).await;
                let update = json!({
                    "op": 3,
                    "d": {
                        "since": null,
                        "activities": if ok {
                            json!([{"name": "Newbiegrader website", "type": 3}])
                        } else {
                            json!([])
                        },
                        "status": if ok { "online" } else { "invisible" },
                        "afk": false,
                    }
                });
                if ws.send(Message::Text(update.to_string())).await.is_err() {
                    break;
                }
            }
            msg = ws.next() => {
                match msg {
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                            if let Some(s) = v.get("s").and_then(|x| x.as_u64()) {
                                seq = Some(s);
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }
    Ok(())
}
