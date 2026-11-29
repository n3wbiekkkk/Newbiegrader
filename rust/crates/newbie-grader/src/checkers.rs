use regex::Regex;
use similar::{ChangeTag, TextDiff};
use std::sync::LazyLock;

static DECIMAL2_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^-?\d+\.\d{2}$").expect("valid decimal2 regex"));

pub fn check_exact(expected: &str, actual: &str) -> bool {
    let e: Vec<&str> = expected.trim_end_matches(&['\r', '\n'][..]).split('\n').collect();
    let a: Vec<&str> = actual.trim_end_matches(&['\r', '\n'][..]).split('\n').collect();
    if e.len() != a.len() {
        return false;
    }
    e.iter()
        .zip(a.iter())
        .all(|(x, y)| x.trim_end_matches('\r') == y.trim_end_matches('\r'))
}

pub fn check_token(expected: &str, actual: &str) -> bool {
    if expected == actual {
        return true;
    }
    let mut et = expected.split_whitespace();
    let mut at = actual.split_whitespace();
    loop {
        match (et.next(), at.next()) {
            (Some(x), Some(y)) if x == y => continue,
            (None, None) => return true,
            _ => return false,
        }
    }
}

pub fn check_float(expected: &str, actual: &str, tol: f64) -> bool {
    let et: Vec<&str> = expected.split_whitespace().collect();
    let at: Vec<&str> = actual.split_whitespace().collect();
    if et.len() != at.len() {
        return false;
    }
    for (x, y) in et.iter().zip(at.iter()) {
        match (x.parse::<f64>(), y.parse::<f64>()) {
            (Ok(fx), Ok(fy)) => {
                if fx.is_nan() || fy.is_nan() {
                    if !(fx.is_nan() && fy.is_nan()) {
                        return false;
                    }
                    continue;
                }
                if fx.is_infinite() || fy.is_infinite() {
                    if fx != fy {
                        return false;
                    }
                    continue;
                }
                let abs_diff = (fx - fy).abs();
                let rel_denom = 1.0_f64.max(fx.abs()).max(fy.abs());
                if abs_diff > tol && abs_diff / rel_denom > tol {
                    return false;
                }
            }
            _ => {
                if x != y {
                    return false;
                }
            }
        }
    }
    true
}

pub fn check_decimal2(expected: &str, actual: &str, tol: f64) -> bool {
    if expected == actual && tol >= 0.0 {
        return expected
            .split_whitespace()
            .all(|token| DECIMAL2_RE.is_match(token));
    }
    let e: Vec<&str> = expected.trim_end_matches(&['\r', '\n'][..]).split('\n').collect();
    let a: Vec<&str> = actual.trim_end_matches(&['\r', '\n'][..]).split('\n').collect();
    if e.len() != a.len() {
        return false;
    }
    for (x, y) in e.iter().zip(a.iter()) {
        let et: Vec<&str> = x.split_whitespace().collect();
        let at: Vec<&str> = y.split_whitespace().collect();
        if et.len() != at.len() {
            return false;
        }
        for (u, v) in et.iter().zip(at.iter()) {
            if !DECIMAL2_RE.is_match(u) || !DECIMAL2_RE.is_match(v) {
                return false;
            }
            let (Ok(fu), Ok(fv)) = (u.parse::<f64>(), v.parse::<f64>()) else {
                return false;
            };
            if (fu - fv).abs() > tol {
                return false;
            }
        }
    }
    true
}

pub fn run_checker(checker: &str, expected: &str, actual: &str, tol: f64) -> bool {
    match checker {
        "exact" => check_exact(expected, actual),
        "float" => check_float(expected, actual, tol),
        "decimal2" => check_decimal2(expected, actual, tol),
        _ => check_token(expected, actual),
    }
}

pub fn visible(s: &str) -> String {
    s.replace(' ', "·").replace('\t', "→").replace('\r', "␍")
}

fn whitespace_hints(expected: &str, actual: &str, e: &[&str], a: &[&str]) -> Vec<String> {
    let mut hints = Vec::new();
    let e_trail = e.iter().filter(|l| **l != l.trim_end()).count();
    let a_trail = a.iter().filter(|l| **l != l.trim_end()).count();
    if e_trail > 0 || a_trail > 0 {
        hints.push(format!(
            "hint: trailing whitespace — expected lines with trailing ws: {}, actual: {}",
            e_trail, a_trail
        ));
    }
    let tokens_match = expected.split_whitespace().eq(actual.split_whitespace());
    if tokens_match && expected.trim_end_matches('\n') != actual.trim_end_matches('\n') {
        hints.push(
            "hint: tokens match but whitespace/layout differs → fix newlines/spaces (try --strict to force exact)"
                .to_string(),
        );
    }
    hints
}

fn show_diff_head(expected: &str, actual: &str, e: &[&str], a: &[&str], context: usize) -> String {
    let n = e.len().min(a.len());
    let idx = (0..n)
        .find(|&i| e[i].trim_end_matches('\r') != a[i].trim_end_matches('\r'))
        .unwrap_or(n);
    let mut out = vec![format!(
        "output too large for full diff ({} vs {} lines) — first mismatch at line {}",
        e.len(),
        a.len(),
        idx + 1
    )];
    let lo = idx.saturating_sub(context);
    let hi = (e.len().max(a.len())).min(idx + context + 1);
    for i in lo..hi {
        let tag = if i == idx { ">>>" } else { "   " };
        let le = e
            .get(i)
            .map(|s| visible(s))
            .unwrap_or_else(|| "(no line)".into());
        let la = a
            .get(i)
            .map(|s| visible(s))
            .unwrap_or_else(|| "(no line)".into());
        out.push(format!("{} line {}: expected=[{}] actual=[{}]", tag, i + 1, le, la));
    }
    out.extend(whitespace_hints(expected, actual, e, a));
    out.join("\n")
}

pub fn show_diff(expected: &str, actual: &str, max_lines: usize) -> String {
    let e: Vec<&str> = expected.trim_end_matches('\n').split('\n').collect();
    let a: Vec<&str> = actual.trim_end_matches('\n').split('\n').collect();
    if e.len() > 5000 || a.len() > 5000 || expected.len() + actual.len() > 400_000 {
        return show_diff_head(expected, actual, &e, &a, 5);
    }
    let e_norm = e.join("\n");
    let a_norm = a.join("\n");
    let diff = TextDiff::from_lines(&e_norm, &a_norm);
    let mut lines = Vec::new();
    for hunk in diff.unified_diff().context_radius(3).header("expected", "actual").iter_hunks() {
        for line in hunk.to_string().lines() {
            lines.push(visible(line));
        }
    }
    let mut out: Vec<String> = lines.iter().take(max_lines).cloned().collect();
    if lines.len() > max_lines {
        out.push(format!("... ({} more diff lines)", lines.len() - max_lines));
    }
    // Check if there are changes when lines is empty (fallback)
    if out.is_empty() && e_norm != a_norm {
        for change in diff.iter_all_changes().take(max_lines) {
            let prefix = match change.tag() {
                ChangeTag::Delete => "-",
                ChangeTag::Insert => "+",
                ChangeTag::Equal => " ",
            };
            out.push(visible(&format!("{}{}", prefix, change.value().trim_end_matches('\n'))));
        }
    }
    out.extend(whitespace_hints(expected, actual, &e, &a));
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_checkers() {
        assert!(check_exact("hello \n", "hello \r\n"));
        assert!(!check_exact("hello", "hello "));
        assert!(check_token("1  2\n3", "1 2 3\n"));
        assert!(check_float("1.0000001 nan inf", "1.0000002 nan inf", 1e-6));
        assert!(!check_float("1.0", "nan", 1e-6));
        assert!(check_decimal2("3.14 0.00\n", " 3.14  0.00 \r\n", 1e-6));
        assert!(!check_decimal2("1", "1", 1e-6));
        assert!(!check_decimal2("3.140", "3.140", 1e-6));
    }

    #[test]
    fn test_show_diff_and_hints() {
        let d = show_diff("1 2\n", "1  2\n", 20);
        assert!(d.contains("tokens match"));
        assert!(d.contains("·"));
    }
}
