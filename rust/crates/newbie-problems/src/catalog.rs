use newbie_core::{tests_hash, Problem};
use newbie_db::DatabaseClient;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};
use tokio::sync::Mutex;
use std::time::{Duration, Instant};

use crate::backend_files::file_backend;
use crate::store::{cache_ttl_s, problem_source, ProblemError, ProblemExtra, ProblemStore, Snapshot};

struct CatalogState {
    problems: HashMap<String, Problem>,
    numbers: BTreeMap<i64, String>,
    hashes: HashMap<String, String>,
    extra: HashMap<String, ProblemExtra>,
    refreshed_at: Instant,
}

pub struct ProblemCatalog {
    store: Arc<ProblemStore>,
    db: Option<Arc<dyn DatabaseClient>>,
    state: RwLock<CatalogState>,
    refresh_lock: Mutex<()>,
}

impl ProblemCatalog {
    pub fn new(store: Arc<ProblemStore>, db: Option<Arc<dyn DatabaseClient>>) -> Self {
        Self {
            store,
            db,
            state: RwLock::new(CatalogState {
                problems: HashMap::new(),
                numbers: BTreeMap::new(),
                hashes: HashMap::new(),
                extra: HashMap::new(),
                refreshed_at: Instant::now(),
            }),
            refresh_lock: Mutex::new(()),
        }
    }

    pub fn store(&self) -> &Arc<ProblemStore> {
        &self.store
    }

    pub async fn preload(&self) {
        let Ok(src) = problem_source() else {
            return;
        };
        if src == "supabase" {
            let Some(ref db) = self.db else {
                eprintln!("[web] supabase problem store unavailable (no local fallback)");
                return;
            };
            match self.store.load_snapshot(db.as_ref(), false).await {
                Ok(snap) => self.install(snap, false),
                Err(e) => {
                    eprintln!("[web] supabase problem preload failed: {} (no local fallback)", e);
                }
            }
        } else if let Ok(all) = self.store.load_all_local() {
            let mut st = self.state.write().unwrap();
            st.problems.extend(all);
            Self::reindex_locked(&mut st, false);
            st.refreshed_at = Instant::now();
        }
    }

    fn reindex_locked(st: &mut CatalogState, is_supabase: bool) {
        st.numbers.clear();
        let mut keys: Vec<String> = st.problems.keys().cloned().collect();
        keys.sort();
        for pid in keys {
            if let Some(p) = st.problems.get(&pid) {
                if p.no > 0 {
                    st.numbers.entry(p.no).or_insert_with(|| pid.clone());
                }
            }
        }
        if !is_supabase {
            st.hashes.clear();
            for (pid, p) in &st.problems {
                st.hashes.insert(pid.clone(), tests_hash(p));
            }
        }
    }

    fn install(&self, snap: Snapshot, is_supabase: bool) {
        let mut st = self.state.write().unwrap();
        let mut new_meta = snap.meta;
        for (slug, prob) in new_meta.iter_mut() {
            if !prob.description.is_empty() {
                continue;
            }
            if let Some(old) = st.problems.get(slug) {
                let same_hash = st.hashes.get(slug) == snap.hashes.get(slug);
                let old_upd = st.extra.get(slug).map(|e| e.updated_at.as_str()).unwrap_or("");
                let new_upd = snap.extra.get(slug).map(|e| e.updated_at.as_str()).unwrap_or("");
                if same_hash && old_upd == new_upd {
                    prob.description = old.description.clone();
                }
            }
        }
        st.problems = new_meta;
        st.hashes = snap.hashes;
        st.extra = snap.extra;
        Self::reindex_locked(&mut st, is_supabase);
        st.refreshed_at = Instant::now();
    }

    pub fn resolve(&self, token: &str) -> String {
        let t = token.trim();
        let st = self.state.read().unwrap();
        if st.problems.contains_key(t) {
            return t.to_string();
        }
        if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(no) = t.parse::<i64>() {
                if let Some(slug) = st.numbers.get(&no) {
                    return slug.clone();
                }
            }
        }
        t.to_string()
    }

    pub fn all_problems(&self) -> HashMap<String, Problem> {
        self.state.read().unwrap().problems.clone()
    }

    pub fn cached_hash(&self, pid: &str) -> Option<String> {
        self.state.read().unwrap().hashes.get(pid).cloned()
    }

    pub fn has_pdf(&self, pid: &str) -> bool {
        self.state
            .read()
            .unwrap()
            .extra
            .get(pid)
            .map(|e| e.has_pdf)
            .unwrap_or(false)
    }

    pub fn total(&self, pid: &str, prob: &Problem) -> usize {
        if problem_source().ok().as_deref() == Some("supabase") {
            if let Some(ex) = self.state.read().unwrap().extra.get(pid) {
                if ex.tests > 0 {
                    return ex.tests;
                }
            }
        }
        prob.tests.len()
    }

    pub async fn description(&self, prob: &Problem) -> String {
        if !prob.description.is_empty()
            || problem_source().ok().as_deref() != Some("supabase")
        {
            return prob.description.clone();
        }
        let Some(ref db) = self.db else {
            return String::new();
        };
        match self.store.load_statement_md(db.as_ref(), &prob.pid).await {
            Ok(md) => {
                if let Some(entry) = self.state.write().unwrap().problems.get_mut(&prob.pid) {
                    entry.description = md.clone();
                }
                md
            }
            Err(_) => String::new(),
        }
    }

    pub async fn metadata(&self, token: &str) -> Result<Problem, ProblemError> {
        let slug = self.resolve(token);
        if let Some(p) = self.state.read().unwrap().problems.get(&slug).cloned() {
            return Ok(p);
        }
        if problem_source()? != "supabase" {
            return Err(ProblemError::NotFound(slug));
        }
        let db = self
            .db
            .as_ref()
            .ok_or_else(|| ProblemError::Unavailable("problem store unavailable".into()))?;
        let (prob, _) = self.store.load_meta(db.as_ref(), &slug).await?;
        self.remember(&prob);
        Ok(prob)
    }

    pub async fn problem(&self, token: &str) -> Result<Problem, ProblemError> {
        let slug = self.resolve(token);
        let src = problem_source()?;
        let cached = self.state.read().unwrap().problems.get(&slug).cloned();
        if let Some(p) = cached {
            if src == "supabase" && p.tests.len() <= p.samples.len() {
                let db = self
                    .db
                    .as_ref()
                    .ok_or_else(|| ProblemError::Unavailable("problem store unavailable".into()))?;
                let full = self.store.get_problem(&slug, Some(db.as_ref())).await?;
                self.state
                    .write()
                    .unwrap()
                    .problems
                    .insert(slug, full.clone());
                return Ok(full);
            }
            return Ok(p);
        }
        if src != "supabase" {
            return Err(ProblemError::NotFound(slug));
        }
        let db = self
            .db
            .as_ref()
            .ok_or_else(|| ProblemError::Unavailable("problem store unavailable".into()))?;
        let full = self.store.get_problem(&slug, Some(db.as_ref())).await?;
        let h = tests_hash(&full);
        self.remember(&full);
        self.state.write().unwrap().hashes.insert(full.pid.clone(), h);
        Ok(full)
    }

    pub async fn tests_hash(&self, pid: &str) -> String {
        if let Some(hit) = self.state.read().unwrap().hashes.get(pid).cloned() {
            return hit;
        }
        let Some(mut prob) = self.state.read().unwrap().problems.get(pid).cloned() else {
            return String::new();
        };
        if problem_source().ok().as_deref() == Some("supabase")
            && prob.tests.len() == prob.samples.len()
        {
            let Some(ref db) = self.db else {
                return String::new();
            };
            match self.store.get_problem(pid, Some(db.as_ref())).await {
                Ok(full) => {
                    self.remember(&full);
                    prob = full;
                }
                Err(_) => return String::new(),
            }
        }
        let hashed = tests_hash(&prob);
        self.state
            .write()
            .unwrap()
            .hashes
            .insert(pid.to_string(), hashed.clone());
        hashed
    }

    pub fn record_judged(&self, prob: &Problem, hash: &str) {
        let mut st = self.state.write().unwrap();
        if file_backend().ok().as_deref() != Some("local") {
            st.problems.insert(prob.pid.clone(), prob.clone());
        }
        st.hashes.insert(prob.pid.clone(), hash.to_string());
    }

    pub async fn refresh(&self) -> bool {
        if problem_source().ok().as_deref() != Some("supabase") {
            return false;
        }
        let Some(ref db) = self.db else {
            return false;
        };
        let Ok(_guard) = self.refresh_lock.try_lock() else {
            return false;
        };
        match self.store.load_snapshot(db.as_ref(), true).await {
            Ok(snap) => {
                let dropped = self
                    .store
                    .invalidate_stale(&snap.hashes, Some(&snap.extra));
                if !dropped.is_empty() {
                    eprintln!("[web] problem versions changed, dropped cache: {:?}", dropped);
                }
                self.install(snap, true);
                true
            }
            Err(e) => {
                let count = self.state.read().unwrap().problems.len();
                eprintln!("[web] problem refresh failed, keeping {} cached: {}", count, e);
                st_touch_refreshed(&self.state);
                false
            }
        }
    }

    pub fn maybe_spawn_refresh(self: &Arc<Self>) {
        if problem_source().ok().as_deref() != Some("supabase") || self.db.is_none() {
            return;
        }
        let ttl = Duration::from_secs_f64(cache_ttl_s());
        if !ttl.is_zero() && self.state.read().unwrap().refreshed_at.elapsed() < ttl {
            return;
        }
        let this = Arc::clone(self);
        tokio::spawn(async move {
            this.refresh().await;
        });
    }

    fn remember(&self, prob: &Problem) {
        let mut st = self.state.write().unwrap();
        st.problems.insert(prob.pid.clone(), prob.clone());
        if prob.no > 0 {
            st.numbers.entry(prob.no).or_insert_with(|| prob.pid.clone());
        }
    }
}

fn st_touch_refreshed(state: &RwLock<CatalogState>) {
    state.write().unwrap().refreshed_at = Instant::now();
}
