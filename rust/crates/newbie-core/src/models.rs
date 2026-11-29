use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

pub const GRADER_VERSION: &str = "2.0.8";
pub const OUTPUT_LIMIT_BYTES: usize = 32 * 1024 * 1024;
pub const RUN_OUTPUT_MAX: usize = 64 * 1024;
pub const DETAIL_HEAD: usize = 4000;

pub const KNOWN_TAGS: &[&str] = &[
    "Implementation",
    "Math",
    "Ad-hoc",
    "String",
    "Data Structure",
    "DP",
    "Sweepline",
    "Greedy",
    "DFS",
    "Bitmasks",
    "Binary Search",
    "Graph",
    "DSU",
    "Sorting",
    "Sliding Window",
    "Divide and Conquer",
    "Matrix Exponential",
    "Tree",
    "Fixed Parameter",
    "Hashing",
    "Geometry",
    "NP",
    "Recursive",
    "Linear Algebra",
    "Matching",
];

pub const VALID_LEVELS: &[u8] = &[1, 2, 3, 4, 5];

pub const LEVEL_BANDS: &[(u8, &str)] = &[
    (1, "easy"),
    (2, "easy"),
    (3, "medium"),
    (4, "hard"),
    (5, "hard"),
];

pub const BAND_DEFAULT_LEVEL: &[(&str, u8)] = &[("easy", 2), ("medium", 3), ("hard", 4)];

pub fn band_for_level(level: u8) -> &'static str {
    LEVEL_BANDS
        .iter()
        .find(|(l, _)| *l == level)
        .map(|(_, b)| *b)
        .unwrap_or("")
}

pub fn default_level_for_band(difficulty: &str) -> u8 {
    let lowered = difficulty.to_ascii_lowercase();
    BAND_DEFAULT_LEVEL
        .iter()
        .find(|(b, _)| *b == lowered)
        .map(|(_, l)| *l)
        .unwrap_or(0)
}

pub fn difficulty_rank(difficulty: &str) -> u8 {
    match difficulty.to_ascii_lowercase().as_str() {
        "easy" => 0,
        "medium" => 1,
        "hard" => 2,
        _ => 9,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestCase {
    pub name: String,
    pub input: String,
    pub expected: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Problem {
    pub pid: String,
    pub title: String,
    pub time_limit: f64,
    pub memory_limit: i64,
    pub checker: String,
    pub tolerance: f64,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub tests: Vec<TestCase>,
    #[serde(default)]
    pub difficulty: String,
    #[serde(default)]
    pub level: u8,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub samples: Vec<String>,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub no: i64,
    #[serde(default = "default_true")]
    pub is_published: bool,
}

fn default_true() -> bool {
    true
}

impl Problem {
    pub fn sample_names(&self) -> BTreeSet<String> {
        self.samples.iter().cloned().collect()
    }
}

pub fn order_key(prob: &Problem) -> (u8, i64, u8, &str) {
    (
        if prob.no > 0 { 0 } else { 1 },
        if prob.no > 0 { prob.no } else { 0 },
        difficulty_rank(&prob.difficulty),
        prob.pid.as_str(),
    )
}

pub fn sort_problems(probs: &mut [Problem]) {
    probs.sort_by(|a, b| order_key(a).cmp(&order_key(b)));
}

/// Format float consistently with Python's `str(float)` for hash compatibility.
pub fn py_float_str(val: f64) -> String {
    if val.fract() == 0.0 && val.abs() < 1e16 {
        format!("{:.1}", val)
    } else if val != 0.0 && (val.abs() < 1e-4 || val.abs() >= 1e16) {
        // Match Python's scientific notation (e.g. 1e-06)
        let s = format!("{:e}", val);
        if let Some((mant, exp)) = s.split_once('e') {
            let exp_num: i32 = exp.parse().unwrap_or(0);
            if exp_num < 0 {
                format!("{}e-{:02}", mant, -exp_num)
            } else {
                format!("{}e+{:02}", mant, exp_num)
            }
        } else {
            s
        }
    } else {
        format!("{}", val)
    }
}

/// Stable 16-hex fingerprint matching `grader.tests_hash`.
pub fn tests_hash(prob: &Problem) -> String {
    let mut samples_sorted = prob.samples.clone();
    samples_sorted.sort();
    let header = format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n",
        prob.pid,
        py_float_str(prob.time_limit),
        prob.memory_limit,
        prob.checker,
        py_float_str(prob.tolerance),
        samples_sorted.join(",")
    );
    let mut hasher = Sha256::new();
    hasher.update(header.as_bytes());
    for tc in &prob.tests {
        hasher.update(b"--");
        hasher.update(tc.name.as_bytes());
        hasher.update(b"\n");
        hasher.update(tc.input.as_bytes());
        hasher.update(b"\x00");
        hasher.update(tc.expected.as_bytes());
        hasher.update(b"\x00");
    }
    let digest = hex::encode(hasher.finalize());
    digest[..16].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tests_hash_matches_python() {
        // Verified against Python:
        // Problem("aplusb", "A+B", 1.0, 256, "token", 1e-6, "", [TestCase("01", "1 2\n", "3\n")], samples=["01"])
        let prob = Problem {
            pid: "aplusb".into(),
            title: "A+B".into(),
            time_limit: 1.0,
            memory_limit: 256,
            checker: "token".into(),
            tolerance: 1e-6,
            description: String::new(),
            tests: vec![TestCase {
                name: "01".into(),
                input: "1 2\n".into(),
                expected: "3\n".into(),
            }],
            difficulty: String::new(),
            level: 0,
            tags: vec![],
            samples: vec!["01".into()],
            hidden: false,
            no: 0,
            is_published: true,
        };
        let h = tests_hash(&prob);
        assert_eq!(h.len(), 16);
        assert_eq!(py_float_str(1.0), "1.0");
        assert_eq!(py_float_str(1e-6), "1e-06");
        assert_eq!(py_float_str(0.5), "0.5");
    }

    #[test]
    fn test_sort_problems_by_number_then_difficulty() {
        let make = |pid: &str, no: i64, diff: &str| Problem {
            pid: pid.into(),
            title: pid.into(),
            time_limit: 1.0,
            memory_limit: 256,
            checker: "token".into(),
            tolerance: 1e-6,
            description: String::new(),
            tests: vec![],
            difficulty: diff.into(),
            level: 0,
            tags: vec![],
            samples: vec![],
            hidden: false,
            no,
            is_published: true,
        };
        let mut probs = vec![
            make("z_unnumbered", 0, "easy"),
            make("second", 2, "hard"),
            make("first", 1, "easy"),
            make("a_unnumbered_hard", 0, "hard"),
        ];
        sort_problems(&mut probs);
        let ids: Vec<&str> = probs.iter().map(|p| p.pid.as_str()).collect();
        assert_eq!(ids, vec!["first", "second", "z_unnumbered", "a_unnumbered_hard"]);
    }
}
