use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::sync::LazyLock;

pub const REVEAL_ALL: &str = "all";
pub const REVEAL_SAMPLES: &str = "samples";
pub const REVEAL_NONE: &str = "none";
pub const REVEAL_PRACTICE: &str = "practice-failures";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RevealPolicy {
    All,
    Samples,
    None,
    PracticeFailures,
}

impl RevealPolicy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::All => REVEAL_ALL,
            Self::Samples => REVEAL_SAMPLES,
            Self::None => REVEAL_NONE,
            Self::PracticeFailures => REVEAL_PRACTICE,
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            REVEAL_ALL => Self::All,
            REVEAL_NONE => Self::None,
            REVEAL_PRACTICE => Self::PracticeFailures,
            _ => Self::Samples,
        }
    }
}

static HOST_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(/tmp|/app|/root|/home|/usr|/var|/etc)(?:/\S*)?(?:\s|$)").expect("valid regex")
});
static COMPILER_BANNER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^[ \t]*(gcc|g\+\+|javac|java|node|go|rustc).*$").expect("valid regex")
});
static ANSI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*[A-Za-z]").expect("valid regex"));

pub fn sanitize_compile_error(text: &str) -> String {
    // Preserve trailing whitespace delimiter matched by `(?:\s|$)` because Rust's
    // regex crate does not support lookahead `(?=\s|$)`.
    let redacted_paths = HOST_PATH_RE.replace_all(text, |caps: &regex::Captures| {
        let full = caps.get(0).map(|m| m.as_str()).unwrap_or("");
        if let Some(last) = full.chars().last() {
            if last.is_whitespace() {
                return format!("[path]{}", last);
            }
        }
        "[path]".to_string()
    });
    let redacted_banners = COMPILER_BANNER_RE.replace_all(&redacted_paths, "$1 (compiler)");
    redacted_banners.chars().take(4000).collect()
}

pub fn plain_text(text: &str) -> String {
    if !text.contains("\x1b[") {
        return text.to_string();
    }
    ANSI_RE.replace_all(text, "").into_owned()
}

pub fn redact_results(results: &[Value], reveal: &str) -> Vec<Value> {
    let mut out = Vec::with_capacity(results.len());
    for entry in results {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let mut item = Map::new();
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                item.insert(k.clone(), Value::String(plain_text(s)));
            } else {
                item.insert(k.clone(), v.clone());
            }
        }
        let public = item
            .remove("public")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let verdict = item
            .get("verdict")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let is_practice_failure = reveal == REVEAL_PRACTICE
            && item.get("practice_feedback").and_then(|v| v.as_bool()) == Some(true)
            && matches!(verdict.as_str(), "WA" | "RE" | "TLE" | "MLE" | "OLE");

        if (!public && !is_practice_failure) || reveal == REVEAL_NONE {
            let had_detail = match item.remove("detail") {
                Some(Value::String(s)) => !s.is_empty(),
                Some(Value::Null) | None => false,
                Some(_) => true,
            };
            item.remove("stderr");
            item.remove("stdout");
            if had_detail {
                let replacement = match verdict.as_str() {
                    "RE" => "runtime error",
                    "MLE" => "memory limit exceeded",
                    "TLE" => "time limit exceeded",
                    "OLE" => "output limit exceeded",
                    _ => "execution diagnostic withheld",
                };
                item.insert("detail".into(), Value::String(replacement.into()));
            }
        }

        if reveal == REVEAL_ALL || is_practice_failure || (public && reveal != REVEAL_NONE) {
            out.push(Value::Object(item));
            continue;
        }
        item.remove("practice_feedback");
        for k in ["diff", "input", "expected", "actual"] {
            item.remove(k);
        }
        item.insert("hidden".into(), Value::Bool(true));
        out.push(Value::Object(item));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_sanitize_compile_error() {
        let raw = "g++ (Ubuntu 13.2.0) 13.2.0\n/tmp/websub_xyz/solution.cpp:4:5: error: foo\n";
        let clean = sanitize_compile_error(raw);
        assert!(clean.starts_with("g++ (compiler)\n"));
        assert!(clean.contains("[path]"));
        assert!(!clean.contains("/tmp/websub_xyz"));
    }

    #[test]
    fn test_redact_results_practice_failures() {
        let input = vec![
            json!({
                "test": "01",
                "verdict": "AC",
                "public": true,
                "wall_s": 0.01
            }),
            json!({
                "test": "1001",
                "verdict": "WA",
                "public": false,
                "practice_feedback": true,
                "diff": "\x1b[31m-1\x1b[0m",
                "input": "1 2",
                "expected": "3",
                "actual": "4"
            }),
            json!({
                "test": "1002",
                "verdict": "AC",
                "public": false,
                "input": "secret",
                "detail": "secret detail"
            }),
        ];
        let out = redact_results(&input, REVEAL_PRACTICE);
        assert_eq!(out.len(), 3);
        // 01 public AC: kept, no hidden flag
        assert!(out[0].get("hidden").is_none());
        // 1001 practice failure: kept with ANSI stripped
        assert_eq!(out[1].get("diff").and_then(|v| v.as_str()), Some("-1"));
        assert!(out[1].get("hidden").is_none());
        // 1002 private AC: stripped and marked hidden
        assert_eq!(out[2].get("hidden").and_then(|v| v.as_bool()), Some(true));
        assert!(out[2].get("input").is_none());
        assert_eq!(
            out[2].get("detail").and_then(|v| v.as_str()),
            Some("execution diagnostic withheld")
        );
    }
}
