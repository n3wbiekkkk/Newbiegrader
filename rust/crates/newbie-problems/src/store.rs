use newbie_core::models::default_level_for_band;
use newbie_core::{tests_hash, Problem, TestCase, VALID_LEVELS};
use newbie_db::{DatabaseClient, SelectQuery};
use newbie_grader::loader::list_problems as load_local_problems;
use newbie_grader::loader::load_problem as load_local_problem;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;

use crate::backend_files::{download, download_public_pdf, file_backend};

pub const SNAPSHOT_COLUMNS: &str = "slug,no,title,time_limit,memory_limit,checker,tolerance,difficulty,tags,samples,samples_data,hidden,is_published,statement_pdf_path,tests_hash,tests_count,hidden_tests,updated_at";
const MAX_CACHED_PROBLEMS: usize = 200;
const MAX_CACHED_PDFS: usize = 50;
const PDF_CACHE_TTL: Duration = Duration::from_secs(300);

static SLUG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9_]+$").expect("valid slug regex"));

#[derive(Debug, Error)]
pub enum ProblemError {
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Unavailable(String),
}

pub fn problem_source() -> Result<String, ProblemError> {
    let v = std::env::var("GRADER_PROBLEM_SOURCE")
        .unwrap_or_else(|_| "local".into())
        .trim()
        .to_ascii_lowercase();
    let norm = if v.is_empty() { "local".into() } else { v };
    if norm != "local" && norm != "supabase" {
        return Err(ProblemError::Unavailable(format!(
            "unknown GRADER_PROBLEM_SOURCE={:?} (want local|supabase)",
            norm
        )));
    }
    Ok(norm)
}

pub fn problem_bucket() -> String {
    let v = std::env::var("GRADER_PROBLEM_BUCKET")
        .unwrap_or_else(|_| "judge-assets".into())
        .trim()
        .to_string();
    if v.is_empty() {
        "judge-assets".into()
    } else {
        v
    }
}

pub fn cache_ttl_s() -> f64 {
    std::env::var("GRADER_PROBLEM_CACHE_TTL")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .map(|v| v.max(0.0))
        .unwrap_or(30.0)
}

fn problems_dir() -> PathBuf {
    std::env::var("GRADER_PROBLEMS_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("problems"))
}

#[derive(Clone)]
struct CachedProblem {
    problem: Problem,
    tests_hash: String,
    updated_at: String,
    fetched_at: Instant,
}

#[derive(Clone)]
struct CachedPdf {
    data: Vec<u8>,
    fetched_at: Instant,
    version: (String, String),
}

#[derive(Default)]
pub struct ProblemStore {
    problems_cache: Mutex<HashMap<String, CachedProblem>>,
    pdf_cache: Mutex<HashMap<String, CachedPdf>>,
}

#[derive(Debug, Clone, Default)]
pub struct ProblemExtra {
    pub tests: usize,
    pub has_pdf: bool,
    pub updated_at: String,
    pub statement_pdf_path: String,
}

pub struct Snapshot {
    pub meta: HashMap<String, Problem>,
    pub hashes: HashMap<String, String>,
    pub extra: HashMap<String, ProblemExtra>,
}

fn row_to_problem(row: &Value, tests: Vec<TestCase>) -> Problem {
    let tags = row
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let samples = row
        .get("samples")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let difficulty = row
        .get("difficulty")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let level = row
        .get("level")
        .and_then(|v| v.as_i64())
        .filter(|l| (1..=5).contains(l) && VALID_LEVELS.contains(&(*l as u8)))
        .map(|l| l as u8)
        .unwrap_or_else(|| default_level_for_band(&difficulty));

    Problem {
        pid: row
            .get("slug")
            .or_else(|| row.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        title: row
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        time_limit: row
            .get("time_limit")
            .and_then(|v| v.as_f64())
            .unwrap_or(1.0),
        memory_limit: row
            .get("memory_limit")
            .and_then(|v| v.as_i64())
            .unwrap_or(256),
        checker: row
            .get("checker")
            .and_then(|v| v.as_str())
            .unwrap_or("token")
            .to_string(),
        tolerance: row
            .get("tolerance")
            .and_then(|v| v.as_f64())
            .unwrap_or(1e-6),
        description: row
            .get("statement_md")
            .or_else(|| row.get("statement"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        tests,
        difficulty,
        level,
        tags,
        samples,
        hidden: row.get("hidden").and_then(|v| v.as_bool()).unwrap_or(false),
        no: row.get("no").and_then(|v| v.as_i64()).unwrap_or(0),
        is_published: row
            .get("is_published")
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
    }
}

pub fn serialize_problem(prob: &Problem) -> Value {
    serde_json::to_value(prob).unwrap_or(Value::Null)
}

pub fn serialize_problem_metadata(prob: &Problem) -> Value {
    json!({
        "pid": prob.pid,
        "title": prob.title,
        "time_limit": prob.time_limit,
        "memory_limit": prob.memory_limit,
        "checker": prob.checker,
        "tolerance": prob.tolerance,
        "description": prob.description,
        "difficulty": prob.difficulty,
        "level": prob.level,
        "tags": prob.tags,
        "samples": prob.samples,
        "hidden": prob.hidden,
        "no": prob.no,
        "is_published": prob.is_published,
    })
}

impl ProblemStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn invalidate_cache(&self, slug: Option<&str>) {
        let mut pc = self.problems_cache.lock().unwrap();
        let mut pdfc = self.pdf_cache.lock().unwrap();
        match slug {
            None => {
                pc.clear();
                pdfc.clear();
            }
            Some(s) => {
                pc.remove(s);
                pdfc.remove(s);
            }
        }
    }

    pub fn invalidate_stale(
        &self,
        hashes: &HashMap<String, String>,
        extra: Option<&HashMap<String, ProblemExtra>>,
    ) -> Vec<String> {
        let mut dropped = Vec::new();
        let mut pc = self.problems_cache.lock().unwrap();
        let mut pdfc = self.pdf_cache.lock().unwrap();

        let keys: Vec<String> = pc.keys().cloned().collect();
        for slug in keys {
            let entry = &pc[&slug];
            let hash_changed = hashes.get(&slug).map(String::as_str) != Some(entry.tests_hash.as_str());
            let upd_changed = extra
                .map(|ex| {
                    ex.get(&slug)
                        .map(|e| e.updated_at.as_str())
                        .unwrap_or("")
                        != entry.updated_at.as_str()
                })
                .unwrap_or(false);
            if hash_changed || upd_changed {
                pc.remove(&slug);
                pdfc.remove(&slug);
                dropped.push(slug);
            }
        }
        if let Some(ex) = extra {
            let pdf_keys: Vec<String> = pdfc.keys().cloned().collect();
            for slug in pdf_keys {
                let ver = &pdfc[&slug].version;
                let stale = match ex.get(&slug) {
                    None => true,
                    Some(e) => {
                        e.updated_at != ver.0 || e.statement_pdf_path != ver.1
                    }
                };
                if stale {
                    pdfc.remove(&slug);
                }
            }
        }
        dropped
    }

    pub async fn fetch_all_rows(
        &self,
        db: &dyn DatabaseClient,
        columns: &str,
    ) -> Result<Vec<Value>, ProblemError> {
        let mut rows = Vec::new();
        while rows.len() < 10_000 {
            let q = SelectQuery::new(columns)
                .order("no", false)
                .order("slug", false)
                .range(rows.len(), rows.len() + 499)
                .count_exact();
            let res = db
                .select("problems", q)
                .await
                .map_err(|e| ProblemError::Unavailable(format!("problem listing failed: {}", e)))?;
            let batch_len = res.data.len();
            rows.extend(res.data);
            if let Some(total) = res.count {
                if rows.len() as u64 >= total {
                    return Ok(rows);
                }
                if batch_len == 0 {
                    return Err(ProblemError::Unavailable(
                        "incomplete problem catalog".into(),
                    ));
                }
            } else if batch_len == 0 {
                return Ok(rows);
            }
        }
        Err(ProblemError::Unavailable(
            "problem catalog exceeds safe query budget".into(),
        ))
    }

    pub async fn load_snapshot(
        &self,
        db: &dyn DatabaseClient,
        lean: bool,
    ) -> Result<Snapshot, ProblemError> {
        let cols = if lean { SNAPSHOT_COLUMNS } else { "*" };
        let rows = self.fetch_all_rows(db, cols).await?;
        let mut meta = HashMap::new();
        let mut hashes = HashMap::new();
        let mut extra = HashMap::new();

        for row in rows {
            let slug = row
                .get("slug")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if slug.is_empty() {
                continue;
            }
            let mut tests = Vec::new();
            if let Some(arr) = row.get("samples_data").and_then(|v| v.as_array()) {
                for entry in arr {
                    let Some(name) = entry.get("name").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    tests.push(TestCase {
                        name: name.to_string(),
                        input: entry
                            .get("input")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        expected: entry
                            .get("expected")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    });
                }
            }
            tests.sort_by(|a, b| a.name.cmp(&b.name));
            let prob = row_to_problem(&row, tests);
            if prob.pid.is_empty() {
                continue;
            }
            if let Some(th) = row.get("tests_hash").and_then(|v| v.as_str()) {
                if !th.is_empty() {
                    hashes.insert(slug.clone(), th.to_string());
                }
            }
            let mut total = row
                .get("tests_count")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            if total == 0 {
                let hidden_len = row
                    .get("hidden_tests")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                total = hidden_len + prob.samples.len();
            }
            let pdf_path = row
                .get("statement_pdf_path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let updated_at = row
                .get("updated_at")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            extra.insert(
                slug.clone(),
                ProblemExtra {
                    tests: total,
                    has_pdf: !pdf_path.is_empty(),
                    updated_at,
                    statement_pdf_path: pdf_path,
                },
            );
            meta.insert(slug, prob);
        }
        Ok(Snapshot {
            meta,
            hashes,
            extra,
        })
    }

    pub async fn fetch_row(
        &self,
        db: &dyn DatabaseClient,
        slug: &str,
    ) -> Result<Value, ProblemError> {
        let q = SelectQuery::new("*").eq("slug", slug).limit(1);
        let res = db.select("problems", q).await.map_err(|e| {
            ProblemError::Unavailable(format!("problem lookup failed for {:?}: {}", slug, e))
        })?;
        res.data
            .into_iter()
            .next()
            .ok_or_else(|| ProblemError::NotFound(format!("unknown problem: {}", slug)))
    }

    pub async fn load_meta(
        &self,
        db: &dyn DatabaseClient,
        slug: &str,
    ) -> Result<(Problem, Value), ProblemError> {
        let row = self.fetch_row(db, slug).await?;
        let mut tests = Vec::new();
        if let Some(arr) = row.get("samples_data").and_then(|v| v.as_array()) {
            for entry in arr {
                let name = entry
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        ProblemError::Unavailable(format!(
                            "problem {:?} has corrupt samples_data",
                            slug
                        ))
                    })?;
                tests.push(TestCase {
                    name: name.to_string(),
                    input: entry
                        .get("input")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    expected: entry
                        .get("expected")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                });
            }
        }
        tests.sort_by(|a, b| a.name.cmp(&b.name));
        let prob = row_to_problem(&row, tests);
        if prob.pid.is_empty() {
            return Err(ProblemError::Unavailable(format!(
                "problem row for {:?} is missing slug",
                slug
            )));
        }
        Ok((prob, row))
    }

    pub async fn load_statement_md(
        &self,
        db: &dyn DatabaseClient,
        slug: &str,
    ) -> Result<String, ProblemError> {
        let q = SelectQuery::new("statement_md").eq("slug", slug).limit(1);
        let res = db.select("problems", q).await.map_err(|e| {
            ProblemError::Unavailable(format!("statement lookup failed for {:?}: {}", slug, e))
        })?;
        let row = res
            .data
            .into_iter()
            .next()
            .ok_or_else(|| ProblemError::NotFound(format!("unknown problem: {}", slug)))?;
        Ok(row
            .get("statement_md")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string())
    }

    async fn download_asset(
        &self,
        db: &dyn DatabaseClient,
        bucket: &str,
        path: &str,
    ) -> Result<Vec<u8>, ProblemError> {
        let be = file_backend()
            .map_err(|e| ProblemError::Unavailable(format!("file backend invalid: {}", e)))?;
        if be == "local" {
            return download(bucket, path).map_err(|_| {
                ProblemError::Unavailable(
                    "backend problem file unavailable; verify publication".into(),
                )
            });
        }
        db.storage_download(bucket, path)
            .await
            .map_err(|e| ProblemError::Unavailable(format!("storage download failed: {}", e)))
    }

    pub async fn load_problem_supabase(
        &self,
        db: &dyn DatabaseClient,
        slug: &str,
    ) -> Result<Problem, ProblemError> {
        let bucket = problem_bucket();
        let row = self.fetch_row(db, slug).await?;
        let local_files = file_backend().map(|b| b == "local").unwrap_or(false);
        let ttl = Duration::from_secs_f64(cache_ttl_s());
        let row_hash = row.get("tests_hash").and_then(|v| v.as_str()).unwrap_or("");
        let row_updated = row
            .get("updated_at")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        if !local_files {
            let pc = self.problems_cache.lock().unwrap();
            if let Some(entry) = pc.get(slug) {
                if !ttl.is_zero()
                    && entry.fetched_at.elapsed() < ttl
                    && entry.tests_hash == row_hash
                    && entry.updated_at == row_updated
                {
                    return Ok(entry.problem.clone());
                }
            }
        }

        let mut sample_names_list = Vec::new();
        let mut legacy_samples: HashMap<String, (String, String)> = HashMap::new();
        if local_files {
            if let Some(arr) = row.get("samples").and_then(|v| v.as_array()) {
                for s in arr {
                    if let Some(name) = s.as_str() {
                        sample_names_list.push(name.to_string());
                    }
                }
            }
        } else if let Some(arr) = row.get("samples_data").and_then(|v| v.as_array()) {
            for entry in arr {
                let name = entry
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        ProblemError::Unavailable(format!(
                            "problem {:?} has corrupt samples_data",
                            slug
                        ))
                    })?;
                sample_names_list.push(name.to_string());
                legacy_samples.insert(
                    name.to_string(),
                    (
                        entry
                            .get("input")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        entry
                            .get("expected")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    ),
                );
            }
        }

        let mut tests = Vec::new();
        for name in &sample_names_list {
            let (inp, expected) = if local_files {
                let ri = self
                    .download_asset(db, &bucket, &format!("{}/tests/{}.in", slug, name))
                    .await?;
                let ro = self
                    .download_asset(db, &bucket, &format!("{}/tests/{}.out", slug, name))
                    .await?;
                (
                    String::from_utf8(ri).map_err(|_| {
                        ProblemError::Unavailable(format!("problem {:?} has non-UTF8 sample", slug))
                    })?,
                    String::from_utf8(ro).map_err(|_| {
                        ProblemError::Unavailable(format!("problem {:?} has non-UTF8 sample", slug))
                    })?,
                )
            } else {
                legacy_samples.get(name).cloned().unwrap_or_default()
            };
            tests.push(TestCase {
                name: name.clone(),
                input: inp,
                expected,
            });
        }

        let mut hidden_names = Vec::new();
        if let Some(arr) = row.get("hidden_tests").and_then(|v| v.as_array()) {
            for e in arr {
                let n = if let Some(s) = e.as_str() {
                    s.to_string()
                } else if let Some(s) = e.get("name").and_then(|v| v.as_str()) {
                    s.to_string()
                } else {
                    return Err(ProblemError::Unavailable(format!(
                        "problem {:?} has corrupt hidden_tests manifest",
                        slug
                    )));
                };
                if !sample_names_list.contains(&n) {
                    hidden_names.push(n);
                }
            }
        }

        for name in hidden_names {
            let ri = self
                .download_asset(db, &bucket, &format!("{}/tests/{}.in", slug, name))
                .await?;
            let ro = self
                .download_asset(db, &bucket, &format!("{}/tests/{}.out", slug, name))
                .await?;
            tests.push(TestCase {
                name: name.clone(),
                input: String::from_utf8(ri).map_err(|e| {
                    ProblemError::Unavailable(format!(
                        "problem {:?} test {:?} is not UTF-8: {}",
                        slug, name, e
                    ))
                })?,
                expected: String::from_utf8(ro).map_err(|e| {
                    ProblemError::Unavailable(format!(
                        "problem {:?} test {:?} is not UTF-8: {}",
                        slug, name, e
                    ))
                })?,
            });
        }

        if tests.is_empty() {
            return Err(ProblemError::Unavailable(format!(
                "problem {:?} has no tests (refusing to judge)",
                slug
            )));
        }
        tests.sort_by(|a, b| a.name.cmp(&b.name));
        let prob = row_to_problem(&row, tests);
        if prob.pid.is_empty() {
            return Err(ProblemError::Unavailable(format!(
                "problem row for {:?} is missing slug",
                slug
            )));
        }
        if !row_hash.is_empty() {
            let actual = tests_hash(&prob);
            if actual != row_hash {
                return Err(ProblemError::Unavailable(format!(
                    "problem {:?} hash mismatch (row {} != assembled {})",
                    slug, row_hash, actual
                )));
            }
        }
        if !local_files {
            let mut pc = self.problems_cache.lock().unwrap();
            if pc.len() >= MAX_CACHED_PROBLEMS {
                if let Some(oldest_key) = pc
                    .iter()
                    .min_by_key(|(_, v)| v.fetched_at)
                    .map(|(k, _)| k.clone())
                {
                    pc.remove(&oldest_key);
                }
            }
            pc.insert(
                slug.to_string(),
                CachedProblem {
                    problem: prob.clone(),
                    tests_hash: row_hash.to_string(),
                    updated_at: row_updated.to_string(),
                    fetched_at: Instant::now(),
                },
            );
        }
        Ok(prob)
    }

    pub fn load_all_local(&self) -> Result<HashMap<String, Problem>, ProblemError> {
        let dir = problems_dir();
        let probs = load_local_problems(&dir)
            .map_err(|e| ProblemError::Unavailable(e.to_string()))?;
        Ok(probs.into_iter().map(|p| (p.pid.clone(), p)).collect())
    }

    pub async fn get_problem(
        &self,
        slug: &str,
        db: Option<&dyn DatabaseClient>,
    ) -> Result<Problem, ProblemError> {
        if problem_source()? == "local" {
            return load_local_problem(&problems_dir(), slug)
                .map_err(|e| ProblemError::NotFound(e.to_string()));
        }
        let db = db.ok_or_else(|| {
            ProblemError::Unavailable("supabase problem source requires database client".into())
        })?;
        let local_files = file_backend().map(|b| b == "local").unwrap_or(false);
        let ttl = Duration::from_secs_f64(cache_ttl_s());
        if !local_files && !ttl.is_zero() {
            let pc = self.problems_cache.lock().unwrap();
            if let Some(entry) = pc.get(slug) {
                if entry.fetched_at.elapsed() < ttl {
                    return Ok(entry.problem.clone());
                }
            }
        }
        self.load_problem_supabase(db, slug).await
    }

    pub async fn get_statement_pdf(
        &self,
        slug: &str,
        db: Option<&dyn DatabaseClient>,
    ) -> Result<Vec<u8>, ProblemError> {
        if problem_source()? == "local" {
            let f = problems_dir().join(slug).join("statement.pdf");
            if !f.is_file() {
                return Err(ProblemError::NotFound(format!(
                    "no PDF statement for {}",
                    slug
                )));
            }
            return fs::read(f).map_err(|e| ProblemError::Unavailable(e.to_string()));
        }
        {
            let pdfc = self.pdf_cache.lock().unwrap();
            if let Some(entry) = pdfc.get(slug) {
                if entry.fetched_at.elapsed() <= PDF_CACHE_TTL {
                    return Ok(entry.data.clone());
                }
            }
        }
        let db = db.ok_or_else(|| ProblemError::Unavailable("problem store unavailable".into()))?;
        let row = self.fetch_row(db, slug).await?;
        let pdf_path = row
            .get("statement_pdf_path")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| format!("{}/statement.pdf", slug));
        let data = self
            .download_asset(db, &problem_bucket(), &pdf_path)
            .await?;
        if !data.starts_with(b"%PDF") {
            return Err(ProblemError::Unavailable(format!(
                "problem {:?} PDF looks corrupt (missing %PDF header)",
                slug
            )));
        }
        let ver = (
            row.get("updated_at")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            pdf_path,
        );
        let mut pdfc = self.pdf_cache.lock().unwrap();
        if pdfc.len() >= MAX_CACHED_PDFS {
            if let Some(oldest) = pdfc
                .iter()
                .min_by_key(|(_, v)| v.fetched_at)
                .map(|(k, _)| k.clone())
            {
                pdfc.remove(&oldest);
            }
        }
        pdfc.insert(
            slug.to_string(),
            CachedPdf {
                data: data.clone(),
                fetched_at: Instant::now(),
                version: ver,
            },
        );
        Ok(data)
    }

    pub fn get_solution_pdf(&self, slug: &str) -> Result<Vec<u8>, ProblemError> {
        let src = problem_source()?;
        if !SLUG_RE.is_match(slug) {
            return Err(ProblemError::NotFound("unknown solution".into()));
        }
        let data = if src == "local" {
            let path = problems_dir().join(slug).join("solution.pdf");
            if !path.is_file() {
                None
            } else {
                Some(fs::read(path).map_err(|_| ProblemError::Unavailable("solution file unavailable".into()))?)
            }
        } else if file_backend().map_err(|_| ProblemError::Unavailable("solution file unavailable".into()))?
            == "local"
        {
            download_public_pdf(&problem_bucket(), &format!("{}/solution.pdf", slug))
                .map_err(|_| ProblemError::Unavailable("solution file unavailable".into()))?
        } else {
            return Err(ProblemError::Unavailable(
                "solutions require protected backend files".into(),
            ));
        };
        let Some(bytes) = data else {
            return Err(ProblemError::NotFound("no solution for this problem".into()));
        };
        if !bytes.starts_with(b"%PDF") {
            return Err(ProblemError::Unavailable("solution PDF is corrupt".into()));
        }
        Ok(bytes)
    }
}
