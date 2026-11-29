use anyhow::{bail, Context, Result};
use newbie_core::models::default_level_for_band;
use newbie_core::{Problem, TestCase, KNOWN_TAGS, VALID_LEVELS};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

pub fn load_problem(problems_dir: &Path, pid: &str) -> Result<Problem> {
    let pdir = problems_dir.join(pid);
    if !pdir.is_dir() {
        bail!("Problem '{}' not found. Run `newbie-grader list`.", pid);
    }
    let cfg_path = pdir.join("config.json");
    let cfg: Value = if cfg_path.exists() {
        let raw = fs::read_to_string(&cfg_path)
            .with_context(|| format!("failed reading {}", cfg_path.display()))?;
        serde_json::from_str(&raw)
            .with_context(|| format!("invalid JSON in {}", cfg_path.display()))?
    } else {
        Value::Object(Default::default())
    };

    let title = cfg
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or(pid)
        .to_string();

    let time_limit = match cfg.get("time_limit") {
        None | Some(Value::Null) => 1.0,
        Some(v) => v
            .as_f64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
            .with_context(|| format!("Problem '{}' has invalid time_limit ({:?})", pid, v))?,
    };
    if !(time_limit > 0.0 && time_limit <= 60.0) || time_limit.is_nan() || time_limit.is_infinite()
    {
        bail!(
            "Problem '{}' has invalid time_limit ({}): must be 0 < x <= 60",
            pid,
            time_limit
        );
    }

    let memory_limit = match cfg.get("memory_limit") {
        None | Some(Value::Null) => 256,
        Some(v) => v
            .as_i64()
            .or_else(|| v.as_f64().map(|f| f as i64))
            .with_context(|| format!("Problem '{}' has invalid memory_limit ({:?})", pid, v))?,
    };
    if !(16..=4096).contains(&memory_limit) {
        bail!(
            "Problem '{}' has invalid memory_limit ({}): must be 16..4096",
            pid,
            memory_limit
        );
    }

    let checker = cfg
        .get("checker")
        .and_then(|v| v.as_str())
        .unwrap_or("token")
        .to_string();
    if !matches!(checker.as_str(), "token" | "exact" | "float" | "decimal2") {
        bail!(
            "Problem '{}' has unknown checker ({:?}): must be token|exact|float|decimal2",
            pid,
            checker
        );
    }

    let tolerance = match cfg.get("tolerance") {
        None | Some(Value::Null) => 1e-6,
        Some(v) => v
            .as_f64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
            .with_context(|| format!("Problem '{}' has invalid tolerance ({:?})", pid, v))?,
    };
    if tolerance.is_nan() || tolerance.is_infinite() || !(0.0..=1.0).contains(&tolerance) {
        bail!(
            "Problem '{}' has invalid tolerance ({}): must be 0..1",
            pid,
            tolerance
        );
    }

    let difficulty = cfg
        .get("difficulty")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let tags: Vec<String> = cfg
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    for t in &tags {
        if !KNOWN_TAGS.contains(&t.as_str()) {
            eprintln!("WARNING: problem '{}' uses unknown tag '{}'", pid, t);
        }
    }

    let desc_path = pdir.join("statement.md");
    let description = if desc_path.exists() {
        fs::read_to_string(&desc_path).unwrap_or_default()
    } else {
        String::new()
    };

    let mut tests = Vec::new();
    let tdir = pdir.join("tests");
    if tdir.is_dir() {
        let mut ins: Vec<_> = fs::read_dir(&tdir)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("in"))
            .collect();
        ins.sort();
        for inp in ins {
            let outp = inp.with_extension("out");
            if !outp.exists() {
                eprintln!(
                    "WARNING: {} has no matching .out, skipped",
                    inp.file_name().unwrap_or_default().to_string_lossy()
                );
                continue;
            }
            let name = inp
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let input = fs::read_to_string(&inp)?;
            let expected = fs::read_to_string(&outp)?;
            tests.push(TestCase {
                name,
                input,
                expected,
            });
        }
    }
    if tests.is_empty() {
        bail!("Problem '{}' has no tests in problems/{}/tests/", pid, pid);
    }
    tests.sort_by(|a, b| a.name.cmp(&b.name));
    let names: BTreeSet<String> = tests.iter().map(|t| t.name.clone()).collect();

    let mut samples_set = BTreeSet::new();
    match cfg.get("samples") {
        Some(Value::Array(arr)) => {
            for item in arr {
                let s = match item {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    _ => continue,
                };
                if names.contains(&s) {
                    samples_set.insert(s);
                } else {
                    eprintln!("WARNING: problem '{}' sample '{}' not found in tests", pid, s);
                }
            }
        }
        Some(Value::Number(n)) if n.as_i64().unwrap_or(0) > 0 => {
            let count = n.as_i64().unwrap_or(0) as usize;
            for tc in tests.iter().take(count) {
                samples_set.insert(tc.name.clone());
            }
        }
        _ => {}
    }
    let samples: Vec<String> = samples_set.into_iter().collect();
    let hidden = cfg.get("hidden").and_then(|v| v.as_bool()).unwrap_or(false);
    let no = cfg
        .get("no")
        .and_then(|v| v.as_i64())
        .filter(|&n| n >= 0)
        .unwrap_or(0);
    let level = match cfg.get("level") {
        None | Some(Value::Null) => default_level_for_band(&difficulty),
        Some(v) => {
            let raw = v.as_i64().unwrap_or(0);
            if (1..=5).contains(&raw) && VALID_LEVELS.contains(&(raw as u8)) {
                raw as u8
            } else {
                0
            }
        }
    };

    Ok(Problem {
        pid: pid.to_string(),
        title,
        time_limit,
        memory_limit,
        checker,
        tolerance,
        description,
        tests,
        difficulty,
        level,
        tags,
        samples,
        hidden,
        no,
        is_published: true,
    })
}

pub fn list_problems(problems_dir: &Path) -> Result<Vec<Problem>> {
    if !problems_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut dirs: Vec<_> = fs::read_dir(problems_dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    let mut out = Vec::new();
    for pdir in dirs {
        if let Some(pid) = pdir.file_name().and_then(|s| s.to_str()) {
            if let Ok(p) = load_problem(problems_dir, pid) {
                out.push(p);
            }
        }
    }
    Ok(out)
}
