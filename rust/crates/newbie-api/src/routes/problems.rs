use axum::extract::{Extension, Path, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE, ETAG, IF_NONE_MATCH, VARY};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use newbie_core::{sort_problems, tests_hash, Problem, GRADER_VERSION};
use newbie_db::SelectQuery;
use newbie_problems::backend_files::file_backend;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::time::{Duration, Instant};

use crate::routes::api_err;
use crate::session::RequestAuth;
use crate::state::{db_err_response, map_problem_err, AppState};

#[derive(Deserialize)]
pub struct ProblemsQuery {
    #[serde(default)]
    sort: String,
}

async fn browse_cache_control(state: &AppState, pid: &str, auth: &RequestAuth, ttl: u64) -> String {
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    let admin = state.is_admin_email(email, auth.user.as_ref()).await;
    let hidden = state.hidden_pids().await.unwrap_or_default();
    let eff = if admin || hidden.contains(pid) {
        ttl.min(30)
    } else {
        ttl
    };
    format!("private, max-age={}", eff)
}

pub async fn health(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
) -> Response {
    state.catalog.maybe_spawn_refresh();
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    let admin = state.is_admin_email(email, auth.user.as_ref()).await;
    let all = state.catalog.all_problems();
    let mut ids: Vec<String> = if admin {
        all.keys().cloned().collect()
    } else {
        let hidden = state.hidden_pids().await.unwrap_or_default();
        all.keys()
            .filter(|pid| !hidden.contains(*pid))
            .cloned()
            .collect()
    };
    ids.sort();
    let mut body = json!({"ok": true, "count": ids.len()});
    if !email.is_empty() {
        body["problems"] = json!(ids);
    }
    (
        StatusCode::OK,
        [
            (CACHE_CONTROL, HeaderValue::from_static("private, max-age=20")),
            (VARY, HeaderValue::from_static("Cookie, Authorization")),
        ],
        Json(body),
    )
        .into_response()
}

pub async fn languages() -> Response {
    let body = json!({
        "languages": [
            {"id": "python", "name": "Python 3", "ext": ".py"},
            {"id": "c", "name": "C (C11)", "ext": ".c"},
            {"id": "cpp", "name": "C++ (C++17)", "ext": ".cpp"},
        ]
    });
    (
        StatusCode::OK,
        [(CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600"))],
        Json(body),
    )
        .into_response()
}

async fn listed_problems(state: &AppState, email: &str, auth: &RequestAuth, sort: &str) -> Vec<Value> {
    state.catalog.maybe_spawn_refresh();
    let sort_diff = sort.trim().eq_ignore_ascii_case("difficulty");
    let admin = state.is_admin_email(email, auth.user.as_ref()).await;
    let hidden = state.hidden_pids().await.unwrap_or_default();
    let (listed, contest_hidden) = state.contest_problem_sets().await.unwrap_or_default();
    let mut probs: Vec<Problem> = state.catalog.all_problems().into_values().collect();
    if sort_diff {
        let rank = |d: &str| match d.to_ascii_lowercase().as_str() {
            "easy" => 0,
            "medium" => 1,
            "hard" => 2,
            _ => 99,
        };
        probs.sort_by(|a, b| {
            rank(&a.difficulty)
                .cmp(&rank(&b.difficulty))
                .then_with(|| a.no.max(0).cmp(&b.no.max(0)))
                .then_with(|| a.pid.cmp(&b.pid))
        });
    } else {
        sort_problems(&mut probs);
    }

    let mut out = Vec::new();
    for p in probs {
        let is_hidden = hidden.contains(&p.pid);
        if is_hidden && !admin {
            continue;
        }
        let has_pdf = if state.problem_source == "supabase" {
            state.catalog.has_pdf(&p.pid)
        } else {
            state.problems_dir.join(&p.pid).join("statement.pdf").is_file()
        };
        let mut item = json!({
            "id": p.pid,
            "no": p.no,
            "title": p.title,
            "time_limit": p.time_limit,
            "memory_limit": p.memory_limit,
            "checker": p.checker,
            "difficulty": p.difficulty,
            "tags": p.tags,
            "tests": state.catalog.total(&p.pid, &p),
            "samples": p.samples.len(),
            "has_pdf": has_pdf,
        });
        if admin {
            item["hidden"] = json!(is_hidden);
            item["contest_only"] = json!(listed.contains(&p.pid));
            item["config_hidden"] = json!(p.hidden);
            item["contest_hidden"] = json!(contest_hidden.contains(&p.pid));
        }
        out.push(item);
    }
    out
}

pub async fn list_problems(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Query(q): Query<ProblemsQuery>,
) -> Response {
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    let rows = listed_problems(&state, email, &auth, &q.sort).await;
    (
        StatusCode::OK,
        [
            (CACHE_CONTROL, HeaderValue::from_static("private, max-age=20")),
            (VARY, HeaderValue::from_static("Cookie, Authorization")),
        ],
        Json(json!({"problems": rows})),
    )
        .into_response()
}

pub async fn home_preview(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
) -> Response {
    let rows = listed_problems(&state, "", &auth, "").await;
    let mut preview = Vec::new();
    for diff in ["easy", "medium", "hard"] {
        for r in rows
            .iter()
            .filter(|r| r.get("difficulty").and_then(|v| v.as_str()) == Some(diff))
            .take(3)
        {
            preview.push(json!({
                "id": r["id"],
                "no": r["no"],
                "title": r["title"],
                "difficulty": r["difficulty"],
                "tags": r["tags"],
                "time_limit": r["time_limit"],
                "memory_limit": r["memory_limit"],
            }));
        }
    }
    let stats_val = compute_stats(&state).await.unwrap_or_else(|_| json!({"configured": false, "stats": {}}));
    let mut subs_tot = 0i64;
    let mut acc_tot = 0i64;
    if let Some(m) = stats_val.get("stats").and_then(|v| v.as_object()) {
        for v in m.values() {
            subs_tot += v.get("subs").and_then(|x| x.as_i64()).unwrap_or(0);
            acc_tot += v.get("accepted").and_then(|x| x.as_i64()).unwrap_or(0);
        }
    }
    (
        StatusCode::OK,
        [(CACHE_CONTROL, HeaderValue::from_static("private, no-store"))],
        Json(json!({
            "problems": preview,
            "problems_count": rows.len(),
            "summary": {"subs": subs_tot, "accepted": acc_tot},
            "configured": stats_val.get("configured").and_then(|v| v.as_bool()).unwrap_or(false),
        })),
    )
        .into_response()
}

pub async fn problem_detail(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Path(pid): Path<String>,
) -> Response {
    state.catalog.maybe_spawn_refresh();
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    let meta = match state.catalog.metadata(&pid).await {
        Ok(m) => m,
        Err(e) => return map_problem_err(e).into_response(),
    };
    if !state.visible_to(&meta.pid, email, auth.user.as_ref()).await {
        return api_err(StatusCode::NOT_FOUND, format!("unknown problem: {}", pid)).into_response();
    }
    let total = state.catalog.total(&meta.pid, &meta);
    let has_pdf = if state.problem_source == "supabase" {
        state.catalog.has_pdf(&meta.pid)
    } else {
        state.problems_dir.join(&meta.pid).join("statement.pdf").is_file()
    };
    let desc = state.catalog.description(&meta).await;
    let th = state.catalog.tests_hash(&meta.pid).await;
    let mut body = json!({
        "id": meta.pid,
        "no": meta.no,
        "title": meta.title,
        "time_limit": meta.time_limit,
        "memory_limit": meta.memory_limit,
        "checker": meta.checker,
        "difficulty": meta.difficulty,
        "tags": meta.tags,
        "tests": total,
        "statement": desc,
        "samples": meta.samples,
        "tests_hash": th,
        "has_pdf": has_pdf,
    });
    if state.is_admin_email(email, auth.user.as_ref()).await {
        let hidden = state.hidden_pids().await.unwrap_or_default();
        let (listed, contest_hidden) = state.contest_problem_sets().await.unwrap_or_default();
        body["hidden"] = json!(hidden.contains(&meta.pid));
        body["contest_only"] = json!(listed.contains(&meta.pid));
        body["config_hidden"] = json!(meta.hidden);
        body["contest_hidden"] = json!(contest_hidden.contains(&meta.pid));
    }
    let cc = browse_cache_control(&state, &meta.pid, &auth, 60).await;
    (
        StatusCode::OK,
        [
            (CACHE_CONTROL, HeaderValue::from_str(&cc).unwrap()),
            (VARY, HeaderValue::from_static("Cookie")),
        ],
        Json(body),
    )
        .into_response()
}

#[axum::debug_handler]
pub async fn problem_sample(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Path((pid, name)): Path<(String, String)>,
) -> Response {
    state.catalog.maybe_spawn_refresh();
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    let meta = match state.catalog.metadata(&pid).await {
        Ok(m) => m,
        Err(e) => return map_problem_err(e).into_response(),
    };
    if !state.visible_to(&meta.pid, email, auth.user.as_ref()).await {
        return api_err(StatusCode::NOT_FOUND, format!("unknown problem: {}", pid)).into_response();
    }
    if !meta.samples.contains(&name) {
        return api_err(
            StatusCode::NOT_FOUND,
            "not a public sample (hidden tests are not served)",
        )
        .into_response();
    }
    let admin = state.is_admin_email(email, auth.user.as_ref()).await;
    if !admin {
        let disc = state.make_disclosure(false, HashSet::new()).await;
        if disc.hidden_sample_problems("").contains(&meta.pid) {
            return api_err(
                StatusCode::NOT_FOUND,
                "not a public sample (hidden tests are not served)",
            )
            .into_response();
        }
    }

    let cc = browse_cache_control(&state, &meta.pid, &auth, 300).await;
    let headers = [
        (CACHE_CONTROL, HeaderValue::from_str(&cc).unwrap()),
        (VARY, HeaderValue::from_static("Cookie")),
    ];

    if state.problem_source == "supabase" {
        if file_backend().ok().as_deref() == Some("local") {
            let bucket = newbie_problems::store::problem_bucket();
            let Ok(inp_b) =
                newbie_problems::download(&bucket, &format!("{}/tests/{}.in", meta.pid, name))
            else {
                return api_err(StatusCode::SERVICE_UNAVAILABLE, "public sample file unavailable")
                    .into_response();
            };
            let Ok(out_b) =
                newbie_problems::download(&bucket, &format!("{}/tests/{}.out", meta.pid, name))
            else {
                return api_err(StatusCode::SERVICE_UNAVAILABLE, "public sample file unavailable")
                    .into_response();
            };
            let (Ok(inp), Ok(out)) = (String::from_utf8(inp_b), String::from_utf8(out_b)) else {
                return api_err(StatusCode::SERVICE_UNAVAILABLE, "public sample file unavailable")
                    .into_response();
            };
            return (
                StatusCode::OK,
                headers,
                Json(json!({"problem": meta.pid, "test": name, "input": inp, "output": out})),
            )
                .into_response();
        }
        let Some(ref db) = state.db else {
            return api_err(StatusCode::INTERNAL_SERVER_ERROR, "problem store unavailable")
                .into_response();
        };
        let row = match state.catalog.store().fetch_row(db.as_ref(), &meta.pid).await {
            Ok(r) => r,
            Err(e) => return map_problem_err(e).into_response(),
        };
        if let Some(arr) = row.get("samples_data").and_then(|v| v.as_array()) {
            for entry in arr {
                if entry.get("name").and_then(|v| v.as_str()) == Some(name.as_str()) {
                    return (
                        StatusCode::OK,
                        headers,
                        Json(json!({
                            "problem": meta.pid,
                            "test": name,
                            "input": entry.get("input").and_then(|v| v.as_str()).unwrap_or(""),
                            "output": entry.get("expected").and_then(|v| v.as_str()).unwrap_or(""),
                        })),
                    )
                        .into_response();
                }
            }
        }
        return api_err(StatusCode::NOT_FOUND, "sample not found").into_response();
    }

    let full = match state.catalog.problem(&meta.pid).await {
        Ok(p) => p,
        Err(e) => return map_problem_err(e).into_response(),
    };
    for tc in full.tests {
        if tc.name == name {
            return (
                StatusCode::OK,
                headers,
                Json(json!({
                    "problem": full.pid,
                    "test": tc.name,
                    "input": tc.input,
                    "output": tc.expected,
                })),
            )
                .into_response();
        }
    }
    api_err(StatusCode::NOT_FOUND, "sample not found").into_response()
}

pub async fn problem_pdf(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    headers: HeaderMap,
    Path(pid): Path<String>,
) -> Response {
    state.catalog.maybe_spawn_refresh();
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    let meta = match state.catalog.metadata(&pid).await {
        Ok(m) => m,
        Err(e) => return map_problem_err(e).into_response(),
    };
    if !state.visible_to(&meta.pid, email, auth.user.as_ref()).await {
        return api_err(StatusCode::NOT_FOUND, format!("unknown problem: {}", pid)).into_response();
    }
    let data = if state.problem_source == "supabase" {
        match state
            .catalog
            .store()
            .get_statement_pdf(&meta.pid, state.db.as_deref())
            .await
        {
            Ok(d) => d,
            Err(e) => return map_problem_err(e).into_response(),
        }
    } else {
        let f = state.problems_dir.join(&meta.pid).join("statement.pdf");
        if !f.is_file() {
            return api_err(StatusCode::NOT_FOUND, "no PDF statement for this problem")
                .into_response();
        }
        match fs::read(f) {
            Ok(d) => d,
            Err(_) => {
                return api_err(StatusCode::INTERNAL_SERVER_ERROR, "problem store unavailable")
                    .into_response()
            }
        }
    };
    let etag = format!("\"{}\"", hex::encode(Sha256::digest(&data)));
    let cc = browse_cache_control(&state, &meta.pid, &auth, 600).await;
    let inm = headers
        .get(IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let matches_etag = inm
        .split(',')
        .map(|s| s.trim().trim_start_matches("W/"))
        .any(|t| t == etag || t == "*");

    let disp = format!("inline; filename=\"{}.pdf\"", meta.pid);
    if matches_etag {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (CONTENT_DISPOSITION, HeaderValue::from_str(&disp).unwrap()),
                (CACHE_CONTROL, HeaderValue::from_str(&cc).unwrap()),
                (VARY, HeaderValue::from_static("Cookie")),
                (ETAG, HeaderValue::from_str(&etag).unwrap()),
            ],
        )
            .into_response();
    }
    (
        StatusCode::OK,
        [
            (CONTENT_TYPE, HeaderValue::from_static("application/pdf")),
            (CONTENT_DISPOSITION, HeaderValue::from_str(&disp).unwrap()),
            (CACHE_CONTROL, HeaderValue::from_str(&cc).unwrap()),
            (VARY, HeaderValue::from_static("Cookie")),
            (ETAG, HeaderValue::from_str(&etag).unwrap()),
        ],
        data,
    )
        .into_response()
}

async fn authorized_solution(
    state: &AppState,
    auth: &RequestAuth,
    pid: &str,
) -> Result<(Problem, Vec<u8>), Response> {
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    if email.is_empty() {
        return Err(api_err(StatusCode::UNAUTHORIZED, "login required").into_response());
    }
    state.catalog.maybe_spawn_refresh();
    let meta = state
        .catalog
        .metadata(pid)
        .await
        .map_err(|e| map_problem_err(e).into_response())?;
    if !state.visible_to(&meta.pid, email, auth.user.as_ref()).await {
        return Err(api_err(StatusCode::NOT_FOUND, "unknown problem").into_response());
    }
    let disc = state.make_disclosure(true, HashSet::new()).await;
    let reason = disc.problem_access_reason(&meta.pid, None);
    if !reason.is_empty() {
        let (code, msg) = match reason.as_str() {
            "contest" => (
                StatusCode::FORBIDDEN,
                "solution is withheld until the contest ends",
            ),
            "hidden" => (StatusCode::NOT_FOUND, "unknown problem"),
            _ => (
                StatusCode::SERVICE_UNAVAILABLE,
                "solution policy unavailable",
            ),
        };
        return Err(api_err(code, msg).into_response());
    }
    let data = state
        .catalog
        .store()
        .get_solution_pdf(&meta.pid)
        .map_err(|e| map_problem_err(e).into_response())?;
    Ok((meta, data))
}

pub async fn problem_solution(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Path(pid): Path<String>,
) -> Response {
    match authorized_solution(&state, &auth, &pid).await {
        Ok((p, _)) => Json(json!({"problem": p.pid, "available": true})).into_response(),
        Err(resp) => resp,
    }
}

pub async fn problem_solution_pdf(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Path(pid): Path<String>,
) -> Response {
    match authorized_solution(&state, &auth, &pid).await {
        Ok((p, data)) => {
            let disp = format!("inline; filename=\"{}-solution.pdf\"", p.pid);
            (
                StatusCode::OK,
                [
                    (CONTENT_TYPE, HeaderValue::from_static("application/pdf")),
                    (CONTENT_DISPOSITION, HeaderValue::from_str(&disp).unwrap()),
                    (
                        CACHE_CONTROL,
                        HeaderValue::from_static("private, max-age=300"),
                    ),
                    (VARY, HeaderValue::from_static("Cookie")),
                ],
                data,
            )
                .into_response()
        }
        Err(resp) => resp,
    }
}

pub async fn version(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
) -> Response {
    state.catalog.maybe_spawn_refresh();
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    let admin = state.is_admin_email(email, auth.user.as_ref()).await;
    let hidden = state.hidden_pids().await.unwrap_or_default();
    let all = state.catalog.all_problems();
    let mut keys: Vec<String> = all.keys().cloned().collect();
    keys.sort();
    let mut tests_map = Map::new();
    for pid in &keys {
        if admin || !hidden.contains(pid) {
            let p = &all[pid];
            let h = state
                .catalog
                .cached_hash(pid)
                .unwrap_or_else(|| tests_hash(p));
            tests_map.insert(
                pid.clone(),
                json!({
                    "hash": h,
                    "tests": state.catalog.total(pid, p),
                    "samples": p.samples,
                }),
            );
        }
    }
    let mut body = json!({
        "version": GRADER_VERSION,
        "build_sha256": state.build_sha256,
        "problems": tests_map.len(),
        "languages": ["c", "cpp", "python"],
        "system": state.host_limits(),
        "tests": Value::Object(tests_map),
        "problem_source": state.problem_source,
    });
    if admin {
        let mut h_sorted: Vec<String> = hidden.into_iter().collect();
        h_sorted.sort();
        body["hidden_problems"] = json!(h_sorted);
        body["problems_total"] = json!(all.len());
    }
    (
        StatusCode::OK,
        [
            (CACHE_CONTROL, HeaderValue::from_static("private, max-age=20")),
            (VARY, HeaderValue::from_static("Cookie, Authorization")),
        ],
        Json(body),
    )
        .into_response()
}

pub async fn compute_stats(state: &AppState) -> Result<Value, (StatusCode, Json<Value>)> {
    let Some(ref db) = state.db else {
        return Ok(json!({"configured": false, "stats": {}}));
    };
    {
        let cache = state.stats_cache.read().unwrap();
        if let Some((at, ref val)) = *cache {
            if at.elapsed() < Duration::from_secs(30) {
                return Ok(val.clone());
            }
        }
    }
    let rows = match db
        .select(
            "problem_stats",
            SelectQuery::new("problem,subs,accepted,best,total_score,solvers").limit(1000),
        )
        .await
    {
        Ok(res) => res.data,
        Err(_) => {
            let q = SelectQuery::new("problem,accepted,score,user_email,contest_id")
                .order("created_at", true)
                .limit(500);
            let res = db.select("submissions", q).await.map_err(db_err_response)?;
            let mut agg: HashMap<String, (i64, i64, i64, i64, HashSet<String>)> = HashMap::new();
            for r in res.data {
                if r.get("contest_id")
                    .map(|v| !v.is_null() && v.as_str() != Some(""))
                    .unwrap_or(false)
                {
                    continue;
                }
                let pid = r
                    .get("problem")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let e = agg.entry(pid).or_insert((0, 0, 0, 0, HashSet::new()));
                e.0 += 1;
                let acc = r.get("accepted").and_then(|v| v.as_bool()).unwrap_or(false);
                if acc {
                    e.1 += 1;
                    if let Some(em) = r.get("user_email").and_then(|v| v.as_str()) {
                        if !em.is_empty() {
                            e.4.insert(em.to_string());
                        }
                    }
                }
                let sc = r.get("score").and_then(|v| v.as_i64()).unwrap_or(0);
                e.2 = e.2.max(sc);
                e.3 += sc;
            }
            agg.into_iter()
                .map(|(k, (subs, acc, best, tot, solvers))| {
                    json!({
                        "problem": k,
                        "subs": subs,
                        "accepted": acc,
                        "best": best,
                        "total_score": tot,
                        "solvers": solvers.len(),
                    })
                })
                .collect()
        }
    };

    let mut out = BTreeMap::new();
    for r in rows {
        let Some(pid) = r.get("problem").and_then(|v| v.as_str()) else {
            continue;
        };
        let subs = r.get("subs").and_then(|v| v.as_i64()).unwrap_or(0);
        let acc = r.get("accepted").and_then(|v| v.as_i64()).unwrap_or(0);
        let best = r.get("best").and_then(|v| v.as_i64()).unwrap_or(0);
        let solvers = r.get("solvers").and_then(|v| v.as_i64()).unwrap_or(0);
        let tot = r.get("total_score").and_then(|v| v.as_i64()).unwrap_or(0);
        let avg = if subs > 0 {
            ((tot as f64 / subs as f64) * 10.0).round() / 10.0
        } else {
            0.0
        };
        out.insert(
            pid.to_string(),
            json!({
                "subs": subs,
                "accepted": acc,
                "best": best,
                "solvers": solvers,
                "avg": avg,
            }),
        );
    }
    let built = json!({"configured": true, "stats": out});
    *state.stats_cache.write().unwrap() = Some((Instant::now(), built.clone()));
    Ok(built)
}

pub async fn stats(State(state): State<AppState>) -> Response {
    state.catalog.maybe_spawn_refresh();
    let val = match compute_stats(&state).await {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let hidden = state.hidden_pids().await.unwrap_or_default();
    let all = state.catalog.all_problems();
    let mut filtered = Map::new();
    if let Some(m) = val.get("stats").and_then(|v| v.as_object()) {
        for (pid, row) in m {
            if all.contains_key(pid) && !hidden.contains(pid) {
                filtered.insert(pid.clone(), row.clone());
            }
        }
    }
    Json(json!({
        "configured": val.get("configured").cloned().unwrap_or(json!(false)),
        "stats": Value::Object(filtered),
    }))
    .into_response()
}
