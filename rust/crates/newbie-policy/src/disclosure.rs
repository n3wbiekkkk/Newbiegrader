use chrono::{DateTime, Utc};
use newbie_core::redaction::{
    redact_results, REVEAL_ALL, REVEAL_NONE, REVEAL_PRACTICE, REVEAL_SAMPLES,
};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use thiserror::Error;

#[derive(Debug, Clone)]
pub struct PublicationInfo {
    pub is_published: bool,
    pub hidden: bool,
}

pub trait DisclosureSource: Send + Sync {
    fn contests(&self) -> anyhow::Result<Vec<Value>>;
    fn peer_contests(&self) -> anyhow::Result<Vec<Value>>;
    fn publication(&self, pid: &str) -> anyhow::Result<Option<PublicationInfo>>;
    fn sample_names(&self, pid: &str) -> HashSet<String>;
    fn resolve_pid(&self, token: &str) -> String;
    fn is_admin(&self, email: &str) -> bool;
    fn contest(&self, cid: &str) -> anyhow::Result<Option<Value>>;
}

#[derive(Debug, Error)]
#[error("peer inspection locked: {reason}")]
pub struct DisclosureDenied {
    pub reason: String,
    pub status_code: u16,
}

impl DisclosureDenied {
    pub fn new(reason: impl Into<String>) -> Self {
        let r = reason.into();
        let status_code = if r == "unavailable" { 503 } else { 403 };
        Self {
            reason: r,
            status_code,
        }
    }
}

pub const CASE_VERDICTS: &[&str] = &["AC", "WA", "TLE", "MLE", "OLE", "CE", "RE"];
pub const COMPLETED_VERDICTS: &[&str] = &["AC", "WA", "TLE", "MLE", "OLE", "CE", "RE", "REJECTED"];
pub const PUBLIC_FIELDS: &[&str] = &[
    "id",
    "created_at",
    "problem",
    "language",
    "name",
    "filename",
    "verdict",
    "accepted",
    "passed",
    "total",
    "score",
    "counts",
    "contest_id",
];

pub fn parse_rfc3339(raw: Option<&Value>) -> Option<DateTime<Utc>> {
    let s = raw?.as_str()?.trim();
    if s.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

pub fn contest_times_valid(contest: &Value) -> bool {
    let Some(obj) = contest.as_object() else {
        return false;
    };
    let Some(start) = parse_rfc3339(obj.get("starts_at")) else {
        return false;
    };
    let Some(end) = parse_rfc3339(obj.get("ends_at")) else {
        return false;
    };
    end > start
}

pub fn public_display_name(name: Option<&Value>) -> String {
    match name.and_then(|v| v.as_str()) {
        Some(s) if !s.trim().is_empty() && !s.contains('@') => s.to_string(),
        _ => "นักเรียน".to_string(),
    }
}

pub struct SubmissionDisclosure<S: DisclosureSource> {
    pub source: S,
    clock: Box<dyn Fn() -> DateTime<Utc> + Send + Sync>,
}

impl<S: DisclosureSource> SubmissionDisclosure<S> {
    pub fn new(source: S) -> Self {
        Self {
            source,
            clock: Box::new(Utc::now),
        }
    }

    pub fn with_clock<F>(source: S, clock: F) -> Self
    where
        F: Fn() -> DateTime<Utc> + Send + Sync + 'static,
    {
        Self {
            source,
            clock: Box::new(clock),
        }
    }

    fn window(&self, contest: &Value) -> &'static str {
        let start = parse_rfc3339(contest.get("starts_at")).unwrap_or_else(Utc::now);
        let end = parse_rfc3339(contest.get("ends_at")).unwrap_or_else(Utc::now);
        let now = (self.clock)();
        if now < start {
            "upcoming"
        } else if now > end {
            "ended"
        } else {
            "running"
        }
    }

    fn contest_reveal(&self, contest: Option<&Value>, owner: &str) -> &'static str {
        if self.source.is_admin(owner) {
            return REVEAL_ALL;
        }
        if let Some(c) = contest {
            if !contest_times_valid(c) {
                return REVEAL_NONE;
            }
            if self.window(c) == "running" && c.get("show_samples").and_then(|v| v.as_bool()) == Some(false) {
                return REVEAL_NONE;
            }
        }
        REVEAL_SAMPLES
    }

    pub fn admission_reveal(&self, contest: Option<&Value>, owner: &str, pid: &str) -> &'static str {
        if contest.is_some() {
            return self.contest_reveal(contest, owner);
        }
        let mut protected = false;
        let Ok(rows) = self.source.contests() else {
            return REVEAL_NONE;
        };
        for row in rows {
            let probs: HashSet<String> = row
                .get("problems")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().or_else(|| x.as_i64().map(|_| "")))
                        .map(|_| String::new())
                        .collect()
                })
                .unwrap_or_default();
            let _ = probs;
            let has_pid = row
                .get("problems")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter().any(|x| {
                        let tok = if let Some(s) = x.as_str() {
                            s.to_string()
                        } else if let Some(n) = x.as_i64() {
                            n.to_string()
                        } else {
                            String::new()
                        };
                        self.source.resolve_pid(&tok) == pid
                    })
                })
                .unwrap_or(false);
            if !has_pid {
                continue;
            }
            if !contest_times_valid(&row) {
                return REVEAL_NONE;
            }
            let win = self.window(&row);
            if win != "ended" {
                protected = true;
                if win == "running"
                    && row.get("show_samples").and_then(|v| v.as_bool()) == Some(false)
                {
                    return REVEAL_NONE;
                }
            }
        }
        if protected {
            REVEAL_SAMPLES
        } else {
            REVEAL_PRACTICE
        }
    }

    fn owner_reveal(&self, row: &Value) -> &'static str {
        let cid = row.get("contest_id").and_then(|v| {
            v.as_str()
                .filter(|s| !s.is_empty())
                .map(String::from)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        });
        let owner = row
            .get("user_email")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let pid = row.get("problem").and_then(|v| v.as_str()).unwrap_or("");
        let Some(cid_str) = cid else {
            return self.admission_reveal(None, owner, pid);
        };
        let Ok(rows) = self.source.contests() else {
            return REVEAL_NONE;
        };
        for c in rows {
            let row_cid = c
                .get("id")
                .and_then(|v| v.as_str().map(String::from).or_else(|| v.as_i64().map(|n| n.to_string())))
                .unwrap_or_default();
            if row_cid == cid_str {
                return self.contest_reveal(Some(&c), owner);
            }
        }
        REVEAL_NONE
    }

    fn project_result(&self, row: &Value, result: &Value, mut reveal: &str) -> Value {
        let has_cid = row
            .get("contest_id")
            .map(|v| !v.is_null() && v.as_str() != Some(""))
            .unwrap_or(false);
        if has_cid && reveal == REVEAL_PRACTICE {
            reveal = REVEAL_SAMPLES;
        }
        let pid = row.get("problem").and_then(|v| v.as_str()).unwrap_or("");
        let samples = self.source.sample_names(pid);
        let raw: Vec<Value> = result
            .get("results")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|c| c.as_object())
                    .map(|obj| {
                        let mut m = obj.clone();
                        let test_name = m.get("test").and_then(|v| v.as_str()).unwrap_or("");
                        let hidden_flag = m.get("hidden").and_then(|v| v.as_bool()).unwrap_or(false);
                        let is_pub = samples.contains(test_name) && !hidden_flag;
                        m.insert("public".into(), Value::Bool(is_pub));
                        Value::Object(m)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut out = result.as_object().cloned().unwrap_or_default();
        out.insert("results".into(), Value::Array(redact_results(&raw, reveal)));
        Value::Object(out)
    }

    pub fn job_result(&self, job: &Value) -> Option<Value> {
        let status = job.get("status").and_then(|v| v.as_str()).unwrap_or("queued");
        if status != "done" {
            return None;
        }
        let result = job.get("result")?;
        if !result.is_object() {
            return None;
        }
        if job.get("kind").and_then(|v| v.as_str()) == Some("playground") {
            return Some(result.clone());
        }
        Some(self.project_result(job, result, self.owner_reveal(job)))
    }

    pub fn history_detail(&self, row: &Value, viewer: &str) -> Result<Value, DisclosureDenied> {
        let owner = row
            .get("user_email")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if owner != viewer && !self.source.is_admin(viewer) {
            let pid = row.get("problem").and_then(|v| v.as_str()).unwrap_or("");
            let cid = row.get("contest_id").and_then(|v| v.as_str());
            let access = self.peer_access(viewer, pid, cid);
            let kind = row.get("kind").and_then(|v| v.as_str()).unwrap_or("submit");
            let status = row.get("status").and_then(|v| v.as_str()).unwrap_or("done");
            let verdict = row.get("verdict").and_then(|v| v.as_str()).unwrap_or("");
            let completed = matches!(kind, "submit" | "rejudge")
                && status == "done"
                && COMPLETED_VERDICTS.contains(&verdict);
            if !access.0 || !completed {
                let reason = if access.1.is_empty() {
                    "incomplete submission".to_string()
                } else {
                    access.1
                };
                return Err(DisclosureDenied::new(reason));
            }
            return Ok(self.peer_detail(row));
        }
        let mut out = row.as_object().cloned().unwrap_or_default();
        out.remove("user_email");
        let results_wrapper = json!({
            "results": row.get("results").cloned().unwrap_or_else(|| Value::Array(vec![]))
        });
        let projected = self.project_result(row, &results_wrapper, self.owner_reveal(row));
        out.insert(
            "results".into(),
            projected.get("results").cloned().unwrap_or(Value::Array(vec![])),
        );
        Ok(Value::Object(out))
    }

    pub fn stored_result(&self, job: &Value, result: &Value) -> Value {
        let raw_reveal = job.get("reveal").and_then(|v| v.as_str()).unwrap_or(REVEAL_SAMPLES);
        let has_cid = job
            .get("contest_id")
            .map(|v| !v.is_null() && v.as_str() != Some(""))
            .unwrap_or(false);
        let reveal = if raw_reveal == REVEAL_NONE {
            REVEAL_NONE
        } else if raw_reveal == REVEAL_PRACTICE && !has_cid {
            REVEAL_PRACTICE
        } else {
            REVEAL_SAMPLES
        };
        self.project_result(job, result, reveal)
    }

    pub fn completion_result(&self, job: &Value, result: &Value) -> Value {
        let reveal = job
            .get("reveal")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(REVEAL_SAMPLES);
        self.project_result(job, result, reveal)
    }

    pub fn hidden_sample_problems(&self, exclude_cid: &str) -> HashSet<String> {
        let mut hidden = HashSet::new();
        let Ok(rows) = self.source.contests() else {
            return hidden;
        };
        for row in rows {
            let cid = row.get("id").and_then(|v| v.as_str()).unwrap_or("");
            if !exclude_cid.is_empty() && cid == exclude_cid {
                continue;
            }
            if !contest_times_valid(&row)
                || (self.window(&row) == "running"
                    && row.get("show_samples").and_then(|v| v.as_bool()) == Some(false))
            {
                if let Some(arr) = row.get("problems").and_then(|v| v.as_array()) {
                    for tok in arr {
                        let s = tok
                            .as_str()
                            .map(String::from)
                            .or_else(|| tok.as_i64().map(|n| n.to_string()))
                            .unwrap_or_default();
                        if !s.is_empty() {
                            hidden.insert(self.source.resolve_pid(&s));
                        }
                    }
                }
            }
        }
        hidden
    }

    pub fn problem_access_reason(&self, pid: &str, contest_id: Option<&str>) -> String {
        let Ok(pub_opt) = self.source.publication(pid) else {
            return "unavailable".into();
        };
        let Some(pub_info) = pub_opt else {
            return "hidden".into();
        };
        if !pub_info.is_published {
            return "hidden".into();
        }
        let Ok(rows) = self.source.peer_contests() else {
            return "unavailable".into();
        };
        let mut related = Vec::new();
        let now = (self.clock)();
        for row in rows {
            let Some(probs) = row.get("problems").and_then(|v| v.as_array()) else {
                return "unavailable".into();
            };
            let has_pid = probs.iter().any(|x| {
                let s = x
                    .as_str()
                    .map(String::from)
                    .or_else(|| x.as_i64().map(|n| n.to_string()))
                    .unwrap_or_default();
                self.source.resolve_pid(&s) == pid
            });
            if !has_pid {
                continue;
            }
            if !contest_times_valid(&row) {
                return "contest".into();
            }
            let Some(end) = parse_rfc3339(row.get("ends_at")) else {
                return "contest".into();
            };
            if now <= end {
                return "contest".into();
            }
            related.push(row);
        }
        if let Some(cid) = contest_id {
            if !cid.is_empty()
                && !related
                    .iter()
                    .any(|r| r.get("id").and_then(|v| v.as_str()) == Some(cid))
            {
                return "contest".into();
            }
        }
        if pub_info.hidden && related.is_empty() {
            return "hidden".into();
        }
        String::new()
    }

    pub fn peer_access(&self, viewer: &str, pid: &str, contest_id: Option<&str>) -> (bool, String) {
        if self.source.is_admin(viewer) {
            return (true, String::new());
        }
        if viewer.is_empty() {
            return (false, "login".into());
        }
        let reason = self.problem_access_reason(pid, contest_id);
        (reason.is_empty(), reason)
    }

    pub fn public_history(row: &Value) -> Value {
        let mut out = Map::new();
        if let Some(obj) = row.as_object() {
            for &key in PUBLIC_FIELDS {
                if let Some(val) = obj.get(key) {
                    if val.is_null() || val.is_string() || val.is_number() || val.is_boolean() {
                        out.insert(key.into(), val.clone());
                    }
                }
            }
            let mut clean_counts = Map::new();
            if let Some(counts) = obj.get("counts").and_then(|v| v.as_object()) {
                for (k, v) in counts {
                    if CASE_VERDICTS.contains(&k.as_str()) {
                        if let Some(n) = v.as_i64() {
                            if n >= 0 {
                                clean_counts.insert(k.clone(), json!(n));
                            }
                        }
                    }
                }
            }
            out.insert("counts".into(), Value::Object(clean_counts));
            out.insert(
                "name".into(),
                Value::String(public_display_name(obj.get("name"))),
            );
        }
        Value::Object(out)
    }

    fn peer_detail(&self, row: &Value) -> Value {
        let mut out = Self::public_history(row)
            .as_object()
            .cloned()
            .unwrap_or_default();
        let code = row
            .get("code")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        out.insert("code".into(), Value::String(code));
        out.insert("peer_inspection".into(), Value::Bool(true));
        let mut safe_results = Vec::new();
        if let Some(arr) = row.get("results").and_then(|v| v.as_array()) {
            for case in arr {
                let Some(cobj) = case.as_object() else {
                    continue;
                };
                let verdict = cobj
                    .get("verdict")
                    .and_then(|v| v.as_str())
                    .filter(|v| CASE_VERDICTS.contains(v))
                    .unwrap_or("UNKNOWN");
                let mut safe = Map::new();
                safe.insert("verdict".into(), Value::String(verdict.into()));
                safe.insert("hidden".into(), Value::Bool(true));
                for key in ["wall_s", "cpu_s", "peak_mb"] {
                    let v = cobj
                        .get(key)
                        .and_then(|x| x.as_f64())
                        .filter(|n| n.is_finite() && *n >= 0.0)
                        .map(|n| json!(n))
                        .unwrap_or(Value::Null);
                    safe.insert(key.into(), v);
                }
                safe_results.push(Value::Object(safe));
            }
        }
        out.insert("results".into(), Value::Array(safe_results));
        Value::Object(out)
    }

    pub fn rejudge_selector(&self) -> RejudgeSelector<'_, S> {
        RejudgeSelector {
            disclosure: self,
            contests: HashMap::new(),
            practice: HashMap::new(),
        }
    }
}

pub struct RejudgeSelector<'a, S: DisclosureSource> {
    disclosure: &'a SubmissionDisclosure<S>,
    contests: HashMap<String, Option<Value>>,
    practice: HashMap<String, &'static str>,
}

impl<'a, S: DisclosureSource> RejudgeSelector<'a, S> {
    pub fn select(&mut self, cid: Option<&str>, owner: &str, pid: &str) -> &'static str {
        match cid.filter(|s| !s.is_empty()) {
            None => {
                if let Some(&r) = self.practice.get(pid) {
                    return r;
                }
                let r = self.disclosure.admission_reveal(None, owner, pid);
                self.practice.insert(pid.to_string(), r);
                r
            }
            Some(c) => {
                if !self.contests.contains_key(c) {
                    let loaded = self.disclosure.source.contest(c).ok().flatten();
                    self.contests.insert(c.to_string(), loaded);
                }
                match self.contests.get(c).and_then(|o| o.as_ref()) {
                    Some(contest) => self.disclosure.contest_reveal(Some(contest), owner),
                    None => REVEAL_NONE,
                }
            }
        }
    }
}
