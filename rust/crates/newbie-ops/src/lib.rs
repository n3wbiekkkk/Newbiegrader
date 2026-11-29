use anyhow::{bail, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;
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

#[allow(dead_code)]
fn _keep_value(_: Value) {}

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
}
