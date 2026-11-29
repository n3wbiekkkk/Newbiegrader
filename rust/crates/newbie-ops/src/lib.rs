use anyhow::{bail, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

static UNIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9@_.-]+$").expect("valid unit regex"));

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckResult {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

pub fn worker_units_from_env() -> Result<Vec<String>> {
    let raw = std::env::var("NEWBIEGRADER_WORKER_UNITS")
        .unwrap_or_else(|_| "newbiegrader-worker.service".into());
    let units: Vec<String> = raw
        .split_whitespace()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    if units.is_empty() || units.iter().any(|u| !UNIT_RE.is_match(u)) {
        bail!("invalid worker unit configuration");
    }
    Ok(units)
}

pub fn check_scope(name: &str) -> &'static str {
    match name {
        "api health"
        | "api role and queue"
        | "judge worker"
        | "cloudflare tunnel"
        | "durable queue"
        | "disk space"
        | "backup freshness"
        | "account retention"
        | "journal errors"
        | "public HTTPS" => "newbiegrader",
        _ => "homeserver",
    }
}

pub fn check_message(name: &str) -> (&'static str, &'static str, &'static str) {
    match name {
        "api health" => (
            "ระบบเว็บ",
            "เว็บอาจใช้งานไม่ได้หรือรายการโจทย์ไม่ครบ",
            "ตรวจ API และรายการโจทย์",
        ),
        "api role and queue" => (
            "การตั้งค่าตรวจคำตอบ",
            "ระบบรับงานอาจทำงานไม่ถูกต้อง",
            "ตรวจ role และคิวฐานข้อมูลของ API",
        ),
        "judge worker" => (
            "ตัวตรวจคำตอบ",
            "คำตอบที่ส่งมาอาจรอคิวนานขึ้น",
            "ตรวจ worker ที่หยุดทำงาน",
        ),
        "cloudflare tunnel" => (
            "การเชื่อมต่อเว็บไซต์",
            "ผู้ใช้อาจเข้าเว็บไม่ได้",
            "ตรวจบริการ tunnel และเครือข่าย",
        ),
        "durable queue" => (
            "คิวตรวจคำตอบ",
            "อาจรับงานหรือดึงงานตรวจไม่ได้",
            "ตรวจการเชื่อมต่อฐานข้อมูล",
        ),
        "disk space" => (
            "พื้นที่เก็บข้อมูล Newbiegrader",
            "พื้นที่สำหรับงานตรวจและสำรองข้อมูลเหลือน้อย",
            "ตรวจพื้นที่ดิสก์ของ Newbiegrader",
        ),
        "backup freshness" => (
            "สำรองข้อมูล Newbiegrader",
            "ยังยืนยันสำเนาสำรองล่าสุดไม่ได้",
            "ตรวจงาน backup และเวลาที่สำเร็จล่าสุด",
        ),
        "account retention" => (
            "งานดูแลข้อมูลบัญชี",
            "งานล้างข้อมูลตามกำหนดยังไม่สำเร็จ",
            "ตรวจ timer และผลการทำงาน retention",
        ),
        "journal errors" => (
            "ข้อผิดพลาดระบบตรวจ",
            "พบข้อผิดพลาดในบันทึกช่วง 1 ชั่วโมงล่าสุด",
            "ตรวจ log ของ API และ worker",
        ),
        "public HTTPS" => (
            "เว็บไซต์จากภายนอก",
            "เส้นทางเข้าเว็บไซต์อาจขัดข้อง",
            "ตรวจ Pages, tunnel และ API",
        ),
        _ => (
            "บริการเพิ่มเติม",
            "บริการยังไม่พร้อมใช้งาน",
            "ตรวจสถานะบริการบนเครื่อง",
        ),
    }
}

pub fn load_env_file(path: &Path) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Ok(txt) = fs::read_to_string(path) else {
        return map;
    };
    for line in txt.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let key = k.trim().to_string();
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            map.insert(key, val);
        }
    }
    map
}

pub fn compute_route_transitions(
    checks: &[CheckResult],
    prev_broken: &HashSet<String>,
) -> (HashSet<String>, Vec<String>, Vec<String>) {
    let now_broken: HashSet<String> = checks
        .iter()
        .filter(|c| !c.ok)
        .map(|c| c.name.clone())
        .collect();
    let newly_broken: Vec<String> = now_broken.difference(prev_broken).cloned().collect();
    let recovered: Vec<String> = prev_broken.difference(&now_broken).cloned().collect();
    (now_broken, newly_broken, recovered)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlertWebhookConfig {
    pub url: String,
    pub token: String,
    pub to: String,
    pub label: String,
    pub routes: BTreeMap<String, String>,
}

pub fn parse_alert_webhook_config(raw: &str) -> Result<AlertWebhookConfig> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("alert webhook config is empty");
    }
    if trimmed.starts_with('{') {
        let v: Value = serde_json::from_str(trimmed)?;
        let url = v
            .get("url")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let token = v
            .get("token")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let to = v
            .get("to")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let label = v
            .get("label")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let mut routes = BTreeMap::new();
        if let Some(obj) = v.get("routes").and_then(|r| r.as_object()) {
            for (scope, entry) in obj {
                let route_url = entry
                    .get("url")
                    .and_then(|x| x.as_str())
                    .or_else(|| entry.as_str())
                    .unwrap_or("")
                    .trim();
                if !route_url.is_empty() {
                    routes.insert(scope.clone(), route_url.to_string());
                }
            }
        }
        if url.is_empty() && routes.is_empty() {
            bail!("alert webhook config has no url or routes");
        }
        return Ok(AlertWebhookConfig {
            url,
            token,
            to,
            label,
            routes,
        });
    }
    Ok(AlertWebhookConfig {
        url: trimmed.to_string(),
        token: String::new(),
        to: String::new(),
        label: String::new(),
        routes: BTreeMap::new(),
    })
}

pub fn resolve_route_url<'a>(cfg: &'a AlertWebhookConfig, scope: &str) -> Option<&'a str> {
    if !cfg.routes.is_empty() {
        return cfg.routes.get(scope).map(|s| s.as_str());
    }
    if cfg.url.is_empty() {
        None
    } else {
        Some(cfg.url.as_str())
    }
}

pub fn format_webhook_delivery(
    url: &str,
    token: &str,
    line_to: &str,
    title: &str,
    description: &str,
    color: u32,
    footer_text: &str,
    plain_text: &str,
) -> (Value, Option<String>) {
    let lowered = url.to_ascii_lowercase();
    if lowered.contains("discord.com/api") || lowered.contains("discordapp.com/api") {
        let body = json!({
            "allowed_mentions": {"parse": []},
            "embeds": [{
                "title": title,
                "description": description,
                "color": color,
                "footer": {"text": footer_text},
            }],
        });
        let auth = if lowered.contains("/channels/") && !token.is_empty() {
            Some(format!("Bot {}", token))
        } else {
            None
        };
        return (body, auth);
    }
    if lowered.contains("hooks.slack.com") {
        return (json!({"text": plain_text}), None);
    }
    if lowered.contains("api.line.me") {
        let line_token = url.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        let auth = if line_token.is_empty() {
            None
        } else {
            Some(format!("Bearer {}", line_token))
        };
        return (
            json!({
                "to": line_to,
                "messages": [{"type": "text", "text": plain_text}],
            }),
            auth,
        );
    }
    if lowered.contains("notify.line.me") {
        return (json!({"message": plain_text}), None);
    }
    (json!({"text": plain_text}), None)
}

pub fn resolve_discord_credential_path_from(
    credentials_dir: Option<&str>,
    bot_file_env: Option<&str>,
) -> PathBuf {
    if let Some(dir) = credentials_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return Path::new(dir).join("discord-alert");
    }
    if let Some(file) = bot_file_env.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(file);
    }
    PathBuf::from("/etc/newbiegrader/discord-bot.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_no_primary_backend_check_in_ops() {
        assert_eq!(check_scope("primary backend"), "homeserver");
        assert_eq!(check_scope("api health"), "newbiegrader");
    }

    #[test]
    fn test_route_transitions() {
        let checks = vec![
            CheckResult {
                name: "api health".into(),
                ok: false,
                detail: "down".into(),
            },
            CheckResult {
                name: "disk space".into(),
                ok: true,
                detail: "ok".into(),
            },
        ];
        let prev = HashSet::from(["disk space".to_string()]);
        let (now, newly, rec) = compute_route_transitions(&checks, &prev);
        assert_eq!(now, HashSet::from(["api health".to_string()]));
        assert_eq!(newly, vec!["api health".to_string()]);
        assert_eq!(rec, vec!["disk space".to_string()]);
    }

    #[test]
    fn test_parse_alert_webhook_routes_and_discord_formatting() {
        let raw = r#"{
            "url": "https://discord.com/api/v10/channels/111/messages",
            "token": "bot-tok-123",
            "label": "newbie",
            "routes": {
                "newbiegrader": {"url": "https://discord.com/api/v10/channels/222/messages"},
                "homeserver": {"url": "https://discord.com/api/v10/channels/333/messages"}
            }
        }"#;
        let cfg = parse_alert_webhook_config(raw).expect("valid config");
        assert_eq!(cfg.label, "newbie");
        assert_eq!(cfg.token, "bot-tok-123");
        let ng_url = resolve_route_url(&cfg, "newbiegrader").expect("ng route");
        assert_eq!(ng_url, "https://discord.com/api/v10/channels/222/messages");

        let (body, auth) = format_webhook_delivery(
            ng_url,
            &cfg.token,
            "",
            "Title",
            "Desc",
            0xE74C3C,
            "Footer",
            "Plain",
        );
        assert_eq!(auth.as_deref(), Some("Bot bot-tok-123"));
        assert_eq!(body["allowed_mentions"]["parse"], json!([]));
        assert_eq!(body["embeds"][0]["title"], json!("Title"));
        assert_eq!(body["embeds"][0]["color"], json!(0xE74C3C));
    }

    #[test]
    fn test_resolve_discord_credential_path_priority() {
        assert_eq!(
            resolve_discord_credential_path_from(Some("/run/credentials/svc"), Some("/tmp/bot.json")),
            PathBuf::from("/run/credentials/svc/discord-alert")
        );
        assert_eq!(
            resolve_discord_credential_path_from(None, Some("/etc/newbiegrader/custom.json")),
            PathBuf::from("/etc/newbiegrader/custom.json")
        );
        assert_eq!(
            resolve_discord_credential_path_from(Some(""), None),
            PathBuf::from("/etc/newbiegrader/discord-bot.json")
        );
    }
}
