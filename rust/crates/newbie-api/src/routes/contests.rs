use axum::extract::{Extension, Path, State};
use axum::http::header::{CACHE_CONTROL, VARY};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Duration, Utc};
use newbie_db::{Filter, SelectQuery};
use newbie_policy::{contest_times_valid, public_display_name};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use uuid::Uuid;

use crate::routes::api_err;
use crate::session::RequestAuth;
use crate::state::{contest_started, contest_window, db_err_response, AppState};

static CONTEST_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{1,39}$").expect("valid contest id regex"));

fn norm_ts(raw: &str, field: &str) -> Result<String, (StatusCode, Json<Value>)> {
    let dt = DateTime::parse_from_rfc3339(raw.trim()).map_err(|_| {
        api_err(
            StatusCode::BAD_REQUEST,
            format!("{} must be ISO-8601 (e.g. 2026-11-01T09:00:00Z)", field),
        )
    })?;
    Ok(dt.with_timezone(&Utc).to_rfc3339())
}

fn seconds_until(raw: Option<&Value>) -> Option<i64> {
    let s = raw?.as_str()?.trim();
    let when = DateTime::parse_from_rfc3339(s).ok()?.with_timezone(&Utc);
    Some((when - Utc::now()).num_seconds())
}

async fn registration_counts(state: &AppState) -> HashMap<String, i64> {
    let mut counts = HashMap::new();
    let Some(ref db) = state.db else {
        return counts;
    };
    if let Ok(res) = db
        .select(
            "contest_registrations",
            SelectQuery::new("contest_id").limit(10_000),
        )
        .await
    {
        for r in res.data {
            if let Some(cid) = r.get("contest_id").and_then(|v| v.as_str()) {
                *counts.entry(cid.to_string()).or_insert(0) += 1;
            }
        }
    }
    counts
}

async fn registered_ids_for(state: &AppState, email: &str, cids: &[String]) -> HashSet<String> {
    let mut out = HashSet::new();
    if email.is_empty() || cids.is_empty() {
        return out;
    }
    let Some(ref db) = state.db else {
        return out;
    };
    let q = SelectQuery::new("contest_id")
        .eq("user_email", email)
        .in_list("contest_id", cids.to_vec());
    if let Ok(res) = db.select("contest_registrations", q).await {
        for r in res.data {
            if let Some(cid) = r.get("contest_id").and_then(|v| v.as_str()) {
                out.insert(cid.to_string());
            }
        }
    }
    out
}

fn contest_public(
    state: &AppState,
    row: &Value,
    admin: bool,
    counts: &HashMap<String, i64>,
    registered_ids: &HashSet<String>,
) -> Value {
    let cid = row.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let status = contest_window(row);
    let show_problems = admin || status != "upcoming";
    let all_probs = state.catalog.all_problems();
    let mut problems = Vec::new();
    if show_problems {
        if let Some(arr) = row.get("problems").and_then(|v| v.as_array()) {
            for raw in arr {
                let tok = raw
                    .as_str()
                    .map(String::from)
                    .or_else(|| raw.as_i64().map(|n| n.to_string()))
                    .unwrap_or_default();
                let pid = state.catalog.resolve(&tok);
                if admin || all_probs.get(&pid).map(|p| p.is_published).unwrap_or(false) {
                    problems.push(pid);
                }
            }
        }
    }
    json!({
        "participants": counts.get(cid).copied().unwrap_or(0),
        "registered": registered_ids.contains(cid),
        "id": cid,
        "title": row.get("title").and_then(|v| v.as_str()).unwrap_or(""),
        "starts_at": row.get("starts_at"),
        "ends_at": row.get("ends_at"),
        "freeze_minutes": row.get("freeze_minutes").and_then(|v| v.as_i64()).unwrap_or(0),
        "show_samples": row.get("show_samples").and_then(|v| v.as_bool()).unwrap_or(true),
        "hide_from_tasks": row.get("hide_from_tasks").and_then(|v| v.as_bool()).unwrap_or(true),
        "status": status,
        "problems": problems,
    })
}

pub async fn list_contests(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
) -> Response {
    let headers = [
        (CACHE_CONTROL, HeaderValue::from_static("private, no-store")),
        (VARY, HeaderValue::from_static("Cookie, Authorization")),
    ];
    let Some(ref db) = state.db else {
        return (
            StatusCode::OK,
            headers,
            Json(json!({"configured": false, "contests": []})),
        )
            .into_response();
    };
    let q = SelectQuery::new("*").order("starts_at", true).limit(200);
    let Ok(res) = db.select("contests", q).await else {
        return (
            StatusCode::OK,
            headers,
            Json(json!({"configured": false, "contests": [], "hint": "contests table missing"})),
        )
            .into_response();
    };
    if res.data.is_empty() {
        return (
            StatusCode::OK,
            headers,
            Json(json!({"configured": true, "contests": []})),
        )
            .into_response();
    }
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    let admin = state.is_admin_email(email, auth.user.as_ref()).await;
    let cids: Vec<String> = res
        .data
        .iter()
        .filter_map(|r| r.get("id").and_then(|v| v.as_str()).map(String::from))
        .collect();
    let (counts, reg_ids) = tokio::join!(
        registration_counts(&state),
        registered_ids_for(&state, email, &cids)
    );
    let contests: Vec<Value> = res
        .data
        .iter()
        .map(|r| contest_public(&state, r, admin, &counts, &reg_ids))
        .collect();
    (
        StatusCode::OK,
        headers,
        Json(json!({"configured": true, "contests": contests})),
    )
        .into_response()
}

pub async fn upsert_contest(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Json(body): Json<Value>,
) -> Response {
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    if !state.is_admin_email(email, auth.user.as_ref()).await {
        return api_err(StatusCode::FORBIDDEN, "admin only").into_response();
    }
    let Some(ref db) = state.db else {
        return api_err(StatusCode::NOT_FOUND, "contests not configured").into_response();
    };
    let cid = body
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !CONTEST_ID_RE.is_match(&cid) {
        return api_err(
            StatusCode::BAD_REQUEST,
            "id must be 2-40 chars: a-z 0-9 _ -",
        )
        .into_response();
    }
    let title_raw = body
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let title: String = if title_raw.is_empty() {
        cid.clone()
    } else {
        title_raw.chars().take(120).collect()
    };
    let starts = match norm_ts(
        body.get("starts_at").and_then(|v| v.as_str()).unwrap_or(""),
        "starts_at",
    ) {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    let ends = match norm_ts(
        body.get("ends_at").and_then(|v| v.as_str()).unwrap_or(""),
        "ends_at",
    ) {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    if ends <= starts {
        return api_err(StatusCode::BAD_REQUEST, "ends_at must be after starts_at")
            .into_response();
    }
    let all_probs = state.catalog.all_problems();
    let problems: Vec<String> = body
        .get("problems")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|x| {
                    let tok = x
                        .as_str()
                        .map(String::from)
                        .or_else(|| x.as_i64().map(|n| n.to_string()))
                        .unwrap_or_default();
                    state.catalog.resolve(&tok)
                })
                .collect()
        })
        .unwrap_or_default();
    let unknown: Vec<&String> = problems
        .iter()
        .filter(|p| !all_probs.contains_key(*p))
        .collect();
    if problems.is_empty() || !unknown.is_empty() {
        return api_err(
            StatusCode::BAD_REQUEST,
            format!(
                "problems must be a non-empty list of problem ids (unknown: {:?})",
                unknown
            ),
        )
        .into_response();
    }
    let freeze = body
        .get("freeze_minutes")
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        .clamp(0, 24 * 60);
    let show_samples = body
        .get("show_samples")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let hide_from_tasks = body
        .get("hide_from_tasks")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let row = json!({
        "id": cid,
        "title": title,
        "starts_at": starts,
        "ends_at": ends,
        "problems": problems,
        "freeze_minutes": freeze,
        "show_samples": show_samples,
        "hide_from_tasks": hide_from_tasks,
        "created_by": email,
    });
    if let Err(e) = db.upsert("contests", row.clone(), "id").await {
        return db_err_response(e).into_response();
    }
    state.bust_contest_cache();
    let counts = registration_counts(&state).await;
    let reg = registered_ids_for(&state, email, &[cid]).await;
    let public = contest_public(&state, &row, true, &counts, &reg);
    Json(json!({"ok": true, "contest": public})).into_response()
}

pub async fn delete_contest(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Path(cid): Path<String>,
) -> Response {
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    if !state.is_admin_email(email, auth.user.as_ref()).await {
        return api_err(StatusCode::FORBIDDEN, "admin only").into_response();
    }
    let Some(ref db) = state.db else {
        return api_err(StatusCode::NOT_FOUND, "contests not configured").into_response();
    };
    if let Err(e) = db
        .delete("contests", vec![Filter::Eq("id".into(), cid)])
        .await
    {
        return db_err_response(e).into_response();
    }
    state.bust_contest_cache();
    Json(json!({"ok": true})).into_response()
}

async fn contest_scoreboard(
    state: &AppState,
    contest: &Value,
    live: bool,
    allowed_pids: &HashSet<String>,
) -> Result<Vec<Value>, (StatusCode, Json<Value>)> {
    let Some(ref db) = state.db else {
        return Ok(Vec::new());
    };
    if allowed_pids.is_empty() {
        return Ok(Vec::new());
    }
    let mut freeze_all = false;
    let mut freeze_cutoff: Option<DateTime<Utc>> = None;
    if !live && !contest_times_valid(contest) {
        freeze_all = true;
    } else if !live && contest_window(contest) == "running" {
        let minutes = contest
            .get("freeze_minutes")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        if minutes > 0 {
            if let Some(end) = contest
                .get("ends_at")
                .and_then(|v| v.as_str())
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc))
            {
                freeze_cutoff = Some(end - Duration::minutes(minutes));
            } else {
                freeze_all = true;
            }
        }
    }

    let cid = contest.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let wanted: Vec<String> = allowed_pids.iter().cloned().collect();
    let mut rows = Vec::new();
    let mut offset = 0usize;
    while offset < 50_000 {
        let q = SelectQuery::new("user_email,name,problem,score,accepted,created_at")
            .eq("contest_id", cid)
            .in_list("problem", wanted.clone())
            .order("created_at", false)
            .order("id", false)
            .range(offset, offset + 999)
            .count_exact();
        let res = db.select("submissions", q).await.map_err(db_err_response)?;
        let batch_len = res.data.len();
        rows.extend(res.data);
        offset += batch_len;
        if let Some(total) = res.count {
            if offset as u64 >= total {
                break;
            }
            if batch_len == 0 {
                return Err(api_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "incomplete scoreboard data",
                ));
            }
        } else if batch_len == 0 {
            break;
        }
    }

    struct UserAgg {
        name: String,
        best: HashMap<String, i64>,
        solved: HashSet<String>,
    }
    let mut users: HashMap<String, UserAgg> = HashMap::new();
    for r in rows {
        let pid = r.get("problem").and_then(|v| v.as_str()).unwrap_or("");
        if !allowed_pids.contains(pid) {
            continue;
        }
        if !live && (freeze_all || freeze_cutoff.is_some()) {
            if freeze_all {
                continue;
            }
            let cutoff = freeze_cutoff.unwrap();
            let frozen = r
                .get("created_at")
                .and_then(|v| v.as_str())
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc) > cutoff)
                .unwrap_or(true);
            if frozen {
                continue;
            }
        }
        let u_email = r.get("user_email").and_then(|v| v.as_str()).unwrap_or("");
        if u_email.is_empty() {
            continue;
        }
        let disp = public_display_name(r.get("name"));
        let entry = users.entry(u_email.to_string()).or_insert_with(|| UserAgg {
            name: disp.clone(),
            best: HashMap::new(),
            solved: HashSet::new(),
        });
        entry.name = disp;
        let sc = r.get("score").and_then(|v| v.as_i64()).unwrap_or(0);
        let prev = entry.best.get(pid).copied().unwrap_or(0);
        entry.best.insert(pid.to_string(), prev.max(sc));
        if r.get("accepted").and_then(|v| v.as_bool()) == Some(true) {
            entry.solved.insert(pid.to_string());
        }
    }

    let mut board: Vec<Value> = users
        .into_values()
        .map(|a| {
            let pts: i64 = a.best.values().sum();
            json!({
                "name": a.name,
                "points": pts,
                "solved": a.solved.len(),
                "per_problem": a.best,
            })
        })
        .collect();
    board.sort_by(|x, y| {
        let px = x["points"].as_i64().unwrap_or(0);
        let py = y["points"].as_i64().unwrap_or(0);
        let sx = x["solved"].as_i64().unwrap_or(0);
        let sy = y["solved"].as_i64().unwrap_or(0);
        py.cmp(&px)
            .then_with(|| sy.cmp(&sx))
            .then_with(|| x["name"].as_str().cmp(&y["name"].as_str()))
    });
    Ok(board)
}

pub async fn contest_detail(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Path(cid): Path<String>,
) -> Response {
    let Some(ref db) = state.db else {
        return api_err(StatusCode::NOT_FOUND, "contests not configured").into_response();
    };
    let Ok(res) = db
        .select("contests", SelectQuery::new("*").eq("id", &cid).limit(1))
        .await
    else {
        return api_err(StatusCode::NOT_FOUND, "unknown contest").into_response();
    };
    let Some(contest) = res.data.into_iter().next() else {
        return api_err(StatusCode::NOT_FOUND, "unknown contest").into_response();
    };
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    let admin = state.is_admin_email(email, auth.user.as_ref()).await;
    let status = contest_window(&contest);
    let started = contest_started(&contest);
    let live = admin || status == "ended";

    let all_probs = state.catalog.all_problems();
    let mut problem_details = Vec::new();
    let mut allowed_pids = HashSet::new();
    if started || admin {
        if let Some(arr) = contest.get("problems").and_then(|v| v.as_array()) {
            for raw in arr {
                let tok = raw
                    .as_str()
                    .map(String::from)
                    .or_else(|| raw.as_i64().map(|n| n.to_string()))
                    .unwrap_or_default();
                let pid = state.catalog.resolve(&tok);
                if let Some(p) = all_probs.get(&pid) {
                    if !p.is_published && !admin {
                        continue;
                    }
                    allowed_pids.insert(pid.clone());
                    problem_details.push(json!({
                        "id": pid,
                        "no": p.no,
                        "title": p.title,
                        "difficulty": p.difficulty,
                        "tags": p.tags,
                        "tests": state.catalog.total(&pid, p),
                        "samples": p.samples.len(),
                        "time_limit": p.time_limit,
                        "memory_limit": p.memory_limit,
                    }));
                }
            }
        }
    }

    let cid_slice = [cid.clone()];
    let (counts, reg_ids) = tokio::join!(
        registration_counts(&state),
        registered_ids_for(&state, email, &cid_slice)
    );
    let public = contest_public(&state, &contest, admin, &counts, &reg_ids);
    let registered = public["registered"].as_bool().unwrap_or(false);
    let board = match contest_scoreboard(&state, &contest, live, &allowed_pids).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let freeze_m = contest
        .get("freeze_minutes")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    let mut body = public;
    body["problem_details"] = json!(problem_details);
    body["frozen"] = json!(!live && freeze_m > 0);
    body["scoreboard"] = json!(board);
    body["problems_open"] = json!(started || admin);
    body["can_submit"] = json!((status == "running" && registered) || admin);
    body["starts_in_s"] = json!(seconds_until(contest.get("starts_at")));
    body["ends_in_s"] = json!(seconds_until(contest.get("ends_at")));
    body["registration_open"] = json!(status != "ended" || admin);
    body["registrations_supported"] = json!(true);

    if admin {
        if let Ok(pr) = db
            .select(
                "contest_registrations",
                SelectQuery::new("user_email,name,registered_at")
                    .eq("contest_id", &cid)
                    .order("registered_at", false)
                    .limit(1000),
            )
            .await
        {
            let plist: Vec<Value> = pr
                .data
                .into_iter()
                .map(|r| {
                    let em = r.get("user_email").and_then(|v| v.as_str()).unwrap_or("");
                    let nm = r
                        .get("name")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(if em.is_empty() { "?" } else { em });
                    json!({
                        "name": nm,
                        "email": em,
                        "at": r.get("registered_at"),
                    })
                })
                .collect();
            body["participants_list"] = json!(plist);
        }
    }

    Json(body).into_response()
}

pub async fn register_contest(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Path(cid): Path<String>,
) -> Response {
    let Some(ref u) = auth.user else {
        return api_err(StatusCode::UNAUTHORIZED, "login first").into_response();
    };
    let Some(ref db) = state.db else {
        return api_err(StatusCode::NOT_FOUND, "contests not configured").into_response();
    };
    let Ok(res) = db
        .select("contests", SelectQuery::new("*").eq("id", &cid).limit(1))
        .await
    else {
        return api_err(StatusCode::NOT_FOUND, "unknown contest").into_response();
    };
    let Some(contest) = res.data.into_iter().next() else {
        return api_err(StatusCode::NOT_FOUND, "unknown contest").into_response();
    };
    if contest_window(&contest) == "ended" && !state.is_admin_email(&u.email, Some(u)).await {
        return api_err(StatusCode::BAD_REQUEST, "contest already ended").into_response();
    }
    let name: String = state
        .profile_display_name(&u.email, &u.name)
        .await
        .chars()
        .take(50)
        .collect();
    if let Err(e) = db
        .upsert(
            "contest_registrations",
            json!({"contest_id": cid, "user_email": u.email, "name": name}),
            "contest_id,user_email",
        )
        .await
    {
        return db_err_response(e).into_response();
    }
    let cnt = db
        .select(
            "contest_registrations",
            SelectQuery::new("contest_id")
                .eq("contest_id", &cid)
                .count_exact()
                .limit(1),
        )
        .await
        .ok()
        .and_then(|r| r.count)
        .unwrap_or(0);
    Json(json!({"ok": true, "registered": true, "participants": cnt})).into_response()
}

pub async fn unregister_contest(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Path(cid): Path<String>,
) -> Response {
    let Some(ref u) = auth.user else {
        return api_err(StatusCode::UNAUTHORIZED, "login first").into_response();
    };
    let Some(ref db) = state.db else {
        return api_err(StatusCode::NOT_FOUND, "contests not configured").into_response();
    };
    let Ok(res) = db
        .select("contests", SelectQuery::new("*").eq("id", &cid).limit(1))
        .await
    else {
        return api_err(StatusCode::NOT_FOUND, "unknown contest").into_response();
    };
    let Some(contest) = res.data.into_iter().next() else {
        return api_err(StatusCode::NOT_FOUND, "unknown contest").into_response();
    };
    if contest_window(&contest) == "running" && !state.is_admin_email(&u.email, Some(u)).await {
        return api_err(
            StatusCode::BAD_REQUEST,
            "contest is running — cannot unregister now",
        )
        .into_response();
    }
    if let Err(e) = db
        .delete(
            "contest_registrations",
            vec![
                Filter::Eq("contest_id".into(), cid.clone()),
                Filter::Eq("user_email".into(), u.email.clone()),
            ],
        )
        .await
    {
        return db_err_response(e).into_response();
    }
    let cnt = db
        .select(
            "contest_registrations",
            SelectQuery::new("contest_id")
                .eq("contest_id", &cid)
                .count_exact()
                .limit(1),
        )
        .await
        .ok()
        .and_then(|r| r.count)
        .unwrap_or(0);
    Json(json!({"ok": true, "registered": false, "participants": cnt})).into_response()
}

pub async fn contest_announcements(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Path(cid): Path<String>,
) -> Response {
    let Some(ref db) = state.db else {
        return Json(json!({"configured": false, "announcements": []})).into_response();
    };
    let Ok(cres) = db
        .select("contests", SelectQuery::new("*").eq("id", &cid).limit(1))
        .await
    else {
        return api_err(StatusCode::NOT_FOUND, "unknown contest").into_response();
    };
    let Some(contest) = cres.data.into_iter().next() else {
        return api_err(StatusCode::NOT_FOUND, "unknown contest").into_response();
    };
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    let admin = state.is_admin_email(email, auth.user.as_ref()).await;
    if !admin && !contest_started(&contest) {
        return Json(json!({"configured": true, "announcements": [], "locked": true}))
            .into_response();
    }
    match db
        .select(
            "contest_announcements",
            SelectQuery::new("id,body,created_at")
                .eq("contest_id", &cid)
                .order("created_at", false)
                .limit(200),
        )
        .await
    {
        Ok(res) => {
            let list: Vec<Value> = res
                .data
                .into_iter()
                .map(|r| {
                    json!({
                        "id": r.get("id"),
                        "body": r.get("body").and_then(|v| v.as_str()).unwrap_or(""),
                        "created_at": r.get("created_at"),
                    })
                })
                .collect();
            Json(json!({"configured": true, "announcements": list})).into_response()
        }
        Err(_) => Json(json!({"configured": true, "announcements": [], "unconfigured": true}))
            .into_response(),
    }
}

pub async fn post_announcement(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    if !state.is_admin_email(email, auth.user.as_ref()).await {
        return api_err(StatusCode::FORBIDDEN, "admin only").into_response();
    }
    let Some(ref db) = state.db else {
        return api_err(StatusCode::NOT_FOUND, "announcements not configured").into_response();
    };
    let text = body
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if !(1..=2000).contains(&text.chars().count()) {
        return api_err(StatusCode::BAD_REQUEST, "body must be 1-2000 characters").into_response();
    }
    let id = Uuid::new_v4().to_string();
    let row = json!({
        "id": id,
        "contest_id": cid,
        "body": text,
        "created_by": email,
    });
    match db.insert("contest_announcements", row, false).await {
        Ok(_) => Json(json!({"ok": true, "id": id})).into_response(),
        Err(e) => db_err_response(e).into_response(),
    }
}
