use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use newbie_core::GRADER_VERSION;
use newbie_db::{Filter, SelectQuery};
use newbie_policy::normalize_email;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

use crate::plagiarism::similar_pairs;
use crate::routes::api_err;
use crate::routes::judge::create_job;
use crate::session::RequestAuth;
use crate::state::{db_err_response, norm_email, AppState};

const REJUDGE_MAX: usize = 200;

#[derive(Deserialize)]
pub struct AdminSubsQuery {
    #[serde(default = "default_one")]
    page: usize,
    #[serde(default = "default_twenty")]
    per_page: usize,
    #[serde(default)]
    problem: Option<String>,
}

fn default_one() -> usize {
    1
}
fn default_twenty() -> usize {
    20
}

#[derive(Deserialize)]
pub struct PlagiarismQuery {
    #[serde(default)]
    problem: String,
    #[serde(default = "default_threshold")]
    threshold: f64,
    #[serde(default = "default_plag_limit")]
    limit: usize,
}

fn default_threshold() -> f64 {
    0.6
}
fn default_plag_limit() -> usize {
    300
}

pub async fn admin_list_admins(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
) -> Response {
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    if !state.is_admin_email(email, auth.user.as_ref()).await {
        return api_err(StatusCode::FORBIDDEN, "admin only").into_response();
    }
    let you = norm_email(email);
    let mut db_rows = Vec::new();
    if let Some(ref db) = state.db {
        match db
            .select(
                "admins",
                SelectQuery::new("email,created_at,created_by").order("created_at", false),
            )
            .await
        {
            Ok(res) => db_rows = res.data,
            Err(e) => return db_err_response(e).into_response(),
        }
    }
    let mut seen = HashSet::new();
    let mut admins = Vec::new();
    let mut env_sorted: Vec<String> = state.admin_emails.iter().cloned().collect();
    env_sorted.sort();
    for em in env_sorted {
        admins.push(json!({
            "email": em,
            "source": "env",
            "removable": false,
            "created_at": null,
            "created_by": "ADMIN_EMAILS",
        }));
        seen.insert(em);
    }
    for r in db_rows {
        let em = norm_email(r.get("email").and_then(|v| v.as_str()).unwrap_or(""));
        if em.is_empty() || !seen.insert(em.clone()) {
            continue;
        }
        admins.push(json!({
            "email": em,
            "source": "database",
            "removable": em != you,
            "created_at": r.get("created_at"),
            "created_by": r.get("created_by").and_then(|v| v.as_str()).unwrap_or(""),
        }));
    }
    let mut candidates = Vec::new();
    if let Some(ref db) = state.db {
        if let Ok(res) = db
            .select(
                "users",
                SelectQuery::new("email,name")
                    .order("created_at", true)
                    .limit(100),
            )
            .await
        {
            for r in res.data {
                let em = norm_email(r.get("email").and_then(|v| v.as_str()).unwrap_or(""));
                if !em.is_empty() && !seen.contains(&em) {
                    candidates.push(json!({
                        "email": em,
                        "name": r.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                    }));
                }
            }
        }
    }
    Json(json!({
        "configured": state.db.is_some(),
        "you": you,
        "admins": admins,
        "candidates": candidates,
    }))
    .into_response()
}

pub async fn admin_add_admin(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Json(body): Json<Value>,
) -> Response {
    let actor = norm_email(auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or(""));
    if !state.is_admin_email(&actor, auth.user.as_ref()).await {
        return api_err(StatusCode::FORBIDDEN, "admin only").into_response();
    }
    let Some(ref db) = state.db else {
        return api_err(StatusCode::NOT_FOUND, "supabase not configured").into_response();
    };
    let raw = body.get("email").and_then(|v| v.as_str()).unwrap_or("");
    let Ok(email) = normalize_email(raw) else {
        return api_err(StatusCode::BAD_REQUEST, "invalid email").into_response();
    };
    if state.admin_emails.contains(&email) {
        return api_err(
            StatusCode::CONFLICT,
            "this email is a bootstrap admin (ADMIN_EMAILS)",
        )
        .into_response();
    }
    if state.is_admin_email(&email, None).await {
        return api_err(StatusCode::CONFLICT, "already an admin").into_response();
    }
    if let Err(e) = db
        .insert(
            "admins",
            json!({"email": email, "created_by": actor}),
            false,
        )
        .await
    {
        let low = e.to_string().to_ascii_lowercase();
        if low.contains("23505") || low.contains("duplicate") || low.contains("unique") {
            return api_err(StatusCode::CONFLICT, "already an admin").into_response();
        }
        return db_err_response(e).into_response();
    }
    Json(json!({"ok": true, "email": email, "source": "database"})).into_response()
}

pub async fn admin_remove_admin(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Path(target_raw): Path<String>,
) -> Response {
    let actor = norm_email(auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or(""));
    if !state.is_admin_email(&actor, auth.user.as_ref()).await {
        return api_err(StatusCode::FORBIDDEN, "admin only").into_response();
    }
    let Ok(target) = normalize_email(&target_raw) else {
        return api_err(StatusCode::BAD_REQUEST, "invalid email").into_response();
    };
    if state.admin_emails.contains(&target) {
        return api_err(
            StatusCode::CONFLICT,
            "bootstrap admins are fixed in ADMIN_EMAILS on the server",
        )
        .into_response();
    }
    if target == actor {
        return api_err(
            StatusCode::BAD_REQUEST,
            "cannot remove your own admin access",
        )
        .into_response();
    }
    let Some(ref db) = state.db else {
        return api_err(StatusCode::NOT_FOUND, "supabase not configured").into_response();
    };
    if !state.is_admin_email(&target, None).await {
        return api_err(StatusCode::NOT_FOUND, "admin not found").into_response();
    }
    if let Err(e) = db
        .delete("admins", vec![Filter::Eq("email".into(), target.clone())])
        .await
    {
        return db_err_response(e).into_response();
    }
    Json(json!({"ok": true, "email": target})).into_response()
}

pub async fn admin_submissions(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Query(q): Query<AdminSubsQuery>,
) -> Response {
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    if !state.is_admin_email(email, auth.user.as_ref()).await {
        return api_err(StatusCode::FORBIDDEN, "admin only").into_response();
    }
    let Some(ref db) = state.db else {
        return api_err(StatusCode::NOT_FOUND, "supabase not configured").into_response();
    };
    let per_page = if matches!(q.per_page, 20 | 50 | 100) {
        q.per_page
    } else {
        20
    };
    let page = q.page.max(1);
    let wanted = q
        .problem
        .as_deref()
        .map(|p| state.catalog.resolve(p))
        .unwrap_or_default();

    let mut sel = SelectQuery::new(
        "id,created_at,user_email,name,problem,language,verdict,accepted,passed,total,score,counts,contest_id",
    )
    .count_exact()
    .order("created_at", true)
    .order("id", true)
    .range((page - 1) * per_page, page * per_page - 1);
    if !wanted.is_empty() {
        sel = sel.eq("problem", &wanted);
    }
    let res = match db.select("submissions", sel).await {
        Ok(r) => r,
        Err(e) => return db_err_response(e).into_response(),
    };
    let total = res.count.unwrap_or(0) as usize;
    let pages = ((total + per_page - 1) / per_page).max(1);
    let fields = [
        "id",
        "created_at",
        "user_email",
        "name",
        "problem",
        "language",
        "verdict",
        "accepted",
        "passed",
        "total",
        "score",
        "counts",
        "contest_id",
    ];
    let subs: Vec<Value> = res
        .data
        .into_iter()
        .map(|r| {
            let mut m = Map::new();
            for &k in &fields {
                m.insert(k.into(), r.get(k).cloned().unwrap_or(Value::Null));
            }
            Value::Object(m)
        })
        .collect();
    Json(json!({
        "configured": true,
        "page": page,
        "per_page": per_page,
        "total": total,
        "pages": pages,
        "submissions": subs,
    }))
    .into_response()
}

pub async fn admin_overview(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
) -> Response {
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    if !state.is_admin_email(email, auth.user.as_ref()).await {
        return api_err(StatusCode::FORBIDDEN, "admin only").into_response();
    }
    let Some(ref db) = state.db else {
        return api_err(StatusCode::NOT_FOUND, "supabase not configured").into_response();
    };
    state.catalog.maybe_spawn_refresh();

    let (u_res, s_res, r_res, ro_res) = tokio::join!(
        db.select("users", SelectQuery::new("email").count_exact().limit(1)),
        db.select(
            "submissions",
            SelectQuery::new("id,created_at,problem,name,language,verdict,accepted,score,counts")
                .order("created_at", true)
                .limit(500)
        ),
        db.select("reports", SelectQuery::new("status").count_exact().limit(1)),
        db.select(
            "reports",
            SelectQuery::new("id")
                .eq("status", "open")
                .count_exact()
                .limit(1)
        )
    );
    let n_users = u_res.map(|r| r.count.unwrap_or(0)).unwrap_or(0);
    let subs = match s_res {
        Ok(r) => r.data,
        Err(e) => return db_err_response(e).into_response(),
    };
    let reps_total = r_res.map(|r| r.count.unwrap_or(0)).unwrap_or(0);
    let rep_open = ro_res.map(|r| r.count.unwrap_or(0)).unwrap_or(0);

    let mut per_problem: HashMap<String, Value> = HashMap::new();
    let mut accepted_count = 0usize;
    for r in &subs {
        let pid = r.get("problem").and_then(|v| v.as_str()).unwrap_or("");
        let acc = r.get("accepted").and_then(|v| v.as_bool()).unwrap_or(false);
        let sc = r.get("score").and_then(|v| v.as_i64()).unwrap_or(0);
        if acc {
            accepted_count += 1;
        }
        let entry = per_problem
            .entry(pid.to_string())
            .or_insert_with(|| json!({"subs": 0, "accepted": 0, "best": 0}));
        entry["subs"] = json!(entry["subs"].as_i64().unwrap_or(0) + 1);
        if acc {
            entry["accepted"] = json!(entry["accepted"].as_i64().unwrap_or(0) + 1);
        }
        entry["best"] = json!(entry["best"].as_i64().unwrap_or(0).max(sc));
    }

    let all_probs = state.catalog.all_problems();
    let hidden = state.hidden_pids().await.unwrap_or_default();
    let (listed, contest_hidden) = state.contest_problem_sets().await.unwrap_or_default();
    let mut hidden_sorted: Vec<String> = hidden.iter().cloned().collect();
    hidden_sorted.sort();
    let contest_only: Vec<Value> = hidden_sorted
        .iter()
        .filter_map(|pid| {
            all_probs.get(pid).map(|p| {
                json!({
                    "id": pid,
                    "title": p.title,
                    "config_hidden": p.hidden,
                    "contest_hidden": contest_hidden.contains(pid),
                    "in_contest": listed.contains(pid),
                })
            })
        })
        .collect();

    let counts = if state.queue_mode == "database" {
        match db.rpc("judge_queue_diagnostics", json!({})).await {
            Ok(v) => v,
            Err(_) => {
                return api_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "judge database unavailable",
                )
                .into_response()
            }
        }
    } else {
        let jobs = state.local_jobs.lock().unwrap();
        let q = jobs
            .values()
            .filter(|j| j.get("status").and_then(|v| v.as_str()) == Some("queued"))
            .count();
        let run = jobs
            .values()
            .filter(|j| j.get("status").and_then(|v| v.as_str()) == Some("running"))
            .count();
        json!({"queued": q, "running": run})
    };

    let queued = counts.get("queued").and_then(|v| v.as_i64()).unwrap_or(0) as usize;
    let fleet = state.worker_fleet();
    let mut jobs_obj = counts.as_object().cloned().unwrap_or_default();
    jobs_obj.insert("queue_depth".into(), json!(queued));
    jobs_obj.insert("workers".into(), fleet["workers"].clone());
    jobs_obj.insert("queue_max".into(), json!(state.queue_max));
    jobs_obj.insert("queue_alert".into(), json!(queued >= 5));
    jobs_obj.insert("queue_full".into(), json!(queued >= state.queue_max));

    let recent: Vec<Value> = subs.iter().take(10).cloned().collect();
    let mut loaded_keys: Vec<String> = all_probs.keys().cloned().collect();
    loaded_keys.sort();
    let mut sys_obj = state.host_limits().as_object().cloned().unwrap_or_default();
    sys_obj.insert("uptime_s".into(), json!(state.boot_time.elapsed().as_secs()));
    sys_obj.insert("problems_loaded".into(), json!(loaded_keys));

    Json(json!({
        "problems": all_probs.len(),
        "problems_public": all_probs.len().saturating_sub(hidden.len()),
        "problems_contest_only": contest_only,
        "users": n_users,
        "submissions": subs.len(),
        "submissions_truncated": subs.len() >= 500,
        "accepted": accepted_count,
        "reports_open": rep_open,
        "reports_total": reps_total,
        "jobs": Value::Object(jobs_obj),
        "per_problem": per_problem,
        "recent": recent,
        "system": Value::Object(sys_obj),
    }))
    .into_response()
}

pub async fn admin_rejudge(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Json(body): Json<Value>,
) -> Response {
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    if !state.is_admin_email(email, auth.user.as_ref()).await {
        return api_err(StatusCode::FORBIDDEN, "admin only").into_response();
    }
    let Some(ref db) = state.db else {
        return api_err(StatusCode::NOT_FOUND, "history not configured").into_response();
    };
    state.catalog.maybe_spawn_refresh();

    let mut ids: Vec<String> = body
        .get("ids")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .take(REJUDGE_MAX)
                .filter_map(|v| {
                    v.as_str()
                        .map(String::from)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    let problem = state.catalog.resolve(
        body.get("problem")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim(),
    );
    let mut limit = body
        .get("limit")
        .and_then(|v| v.as_i64())
        .unwrap_or(50)
        .clamp(1, REJUDGE_MAX as i64) as usize;

    let depth = if state.queue_mode == "database" {
        match db.rpc("judge_queue_diagnostics", json!({})).await {
            Ok(d) => d.get("queued").and_then(|v| v.as_i64()).unwrap_or(0) as usize,
            Err(_) => {
                return api_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "judge database unavailable",
                )
                .into_response()
            }
        }
    } else {
        state
            .local_jobs
            .lock()
            .unwrap()
            .values()
            .filter(|j| j.get("status").and_then(|v| v.as_str()) == Some("queued"))
            .count()
    };

    let budget = REJUDGE_MAX.min(state.queue_max.saturating_sub(depth));
    if budget == 0 {
        return Json(json!({"queued": 0, "skipped": ids.len(), "jobs": []})).into_response();
    }
    let mut over_budget = 0usize;
    if limit > budget {
        limit = budget;
    }
    if ids.len() > budget {
        over_budget = ids.len() - budget;
        ids.truncate(budget);
    }

    let cols = "id,problem,language,filename,name,user_email,code,contest_id";
    let rows = if !ids.is_empty() {
        match db
            .select("submissions", SelectQuery::new(cols).in_list("id", ids.clone()))
            .await
        {
            Ok(r) => r.data,
            Err(e) => return db_err_response(e).into_response(),
        }
    } else {
        if problem.is_empty() {
            return api_err(StatusCode::BAD_REQUEST, "give ids[] or problem").into_response();
        }
        match db
            .select(
                "submissions",
                SelectQuery::new(cols)
                    .eq("problem", &problem)
                    .order("created_at", true)
                    .limit(limit),
            )
            .await
        {
            Ok(r) => r.data,
            Err(e) => return db_err_response(e).into_response(),
        }
    };

    let all_probs = state.catalog.all_problems();
    let disc = state.make_disclosure(true, HashSet::new()).await;
    let mut selector = disc.rejudge_selector();

    let mut queued = Vec::new();
    let mut skipped = Vec::new();
    for row in rows {
        let pid = row.get("problem").and_then(|v| v.as_str()).unwrap_or("");
        let lang = row.get("language").and_then(|v| v.as_str()).unwrap_or("");
        let code = row.get("code").and_then(|v| v.as_str()).unwrap_or("");
        let rid = row
            .get("id")
            .and_then(|v| v.as_str().map(String::from).or_else(|| v.as_i64().map(|n| n.to_string())))
            .unwrap_or_default();
        if code.trim().is_empty()
            || !all_probs.contains_key(pid)
            || !matches!(lang, "python" | "c" | "cpp")
        {
            skipped.push(rid);
            continue;
        }
        let cid = row.get("contest_id").and_then(|v| v.as_str());
        let owner = row.get("user_email").and_then(|v| v.as_str()).unwrap_or("");
        let reveal = selector.select(cid, owner, pid);
        let th = state.catalog.tests_hash(pid).await;
        let job_row = json!({
            "kind": "rejudge",
            "user_email": owner,
            "name": row.get("name").and_then(|v| v.as_str()).unwrap_or(""),
            "problem": pid,
            "language": lang,
            "filename": row.get("filename"),
            "source": code,
            "contest_id": row.get("contest_id"),
            "target_id": row.get("id"),
            "reveal": reveal,
            "tests_hash": th,
            "grader_version": GRADER_VERSION,
        });
        match create_job(&state, job_row, false).await {
            Ok(j) => {
                if let Some(jid) = j.get("id").and_then(|v| v.as_str()) {
                    queued.push(jid.to_string());
                }
            }
            Err((code, _)) if code == StatusCode::SERVICE_UNAVAILABLE => {
                skipped.push(rid);
            }
            Err(e) => return e.into_response(),
        }
    }
    Json(json!({
        "queued": queued.len(),
        "skipped": skipped.len() + over_budget,
        "jobs": queued,
    }))
    .into_response()
}

pub async fn admin_plagiarism(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Query(q): Query<PlagiarismQuery>,
) -> Response {
    state.catalog.maybe_spawn_refresh();
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    if !state.is_admin_email(email, auth.user.as_ref()).await {
        return api_err(StatusCode::FORBIDDEN, "admin only").into_response();
    }
    let problem = state.catalog.resolve(&q.problem);
    if !state.catalog.all_problems().contains_key(&problem) {
        return api_err(StatusCode::BAD_REQUEST, "unknown problem").into_response();
    }
    let Some(ref db) = state.db else {
        return api_err(StatusCode::NOT_FOUND, "history not configured").into_response();
    };
    let threshold = q.threshold.clamp(0.05, 1.0);
    let limit = q.limit.clamp(2, 600);
    let sel = SelectQuery::new("id,name,user_email,language,code,created_at")
        .eq("problem", &problem)
        .order("created_at", true)
        .limit(limit);
    let res = match db.select("submissions", sel).await {
        Ok(r) => r,
        Err(e) => return db_err_response(e).into_response(),
    };
    let rows: Vec<Value> = res
        .data
        .into_iter()
        .filter(|r| {
            !r.get("code")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .is_empty()
        })
        .map(|r| {
            json!({
                "id": r.get("id"),
                "name": r.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or("?"),
                "problem": problem,
                "language": r.get("language").and_then(|v| v.as_str()).unwrap_or(""),
                "code": r.get("code").and_then(|v| v.as_str()).unwrap_or(""),
            })
        })
        .collect();
    let pairs = similar_pairs(&rows, threshold, 12, 6, false).unwrap_or_default();
    Json(json!({
        "problem": problem,
        "threshold": threshold,
        "scanned": rows.len(),
        "pairs": pairs.into_iter().take(200).collect::<Vec<_>>(),
    }))
    .into_response()
}
