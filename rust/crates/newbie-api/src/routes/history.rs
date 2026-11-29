use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Duration, Utc};
use newbie_db::{Filter, SelectQuery};
use newbie_policy::{contest_times_valid, SubmissionDisclosure};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

use crate::routes::api_err;
use crate::session::RequestAuth;
use crate::state::{contest_window, db_err_response, AppState};

#[derive(Deserialize)]
pub struct HistoryQuery {
    #[serde(default)]
    problem: Option<String>,
    #[serde(default = "default_hist_limit")]
    limit: usize,
    #[serde(default)]
    mine: bool,
}

fn default_hist_limit() -> usize {
    20
}

#[derive(Deserialize)]
pub struct ReportsQuery {
    #[serde(default)]
    all: bool,
    #[serde(default)]
    problem: Option<String>,
    #[serde(default = "default_rep_limit")]
    limit: usize,
}

fn default_rep_limit() -> usize {
    50
}

fn contest_result_frozen(contest: Option<&Value>, sub: &Value) -> bool {
    let Some(c) = contest else {
        return false;
    };
    if !contest_times_valid(c) {
        return true;
    }
    if contest_window(c) != "running" {
        return false;
    }
    let minutes = c.get("freeze_minutes").and_then(|v| v.as_i64()).unwrap_or(0);
    if minutes <= 0 {
        return false;
    }
    let parse = |s: Option<&str>| -> Option<DateTime<Utc>> {
        DateTime::parse_from_rfc3339(s?.trim())
            .ok()
            .map(|d| d.with_timezone(&Utc))
    };
    let (Some(end), Some(created)) = (
        parse(c.get("ends_at").and_then(|v| v.as_str())),
        parse(sub.get("created_at").and_then(|v| v.as_str())),
    ) else {
        return true;
    };
    created > end - Duration::minutes(minutes)
}

pub async fn history(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Query(q): Query<HistoryQuery>,
) -> Response {
    let Some(ref db) = state.db else {
        return Json(json!({"configured": false, "submissions": []})).into_response();
    };
    let limit = q.limit.clamp(1, 100);
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    let wanted_problem = q
        .problem
        .as_deref()
        .map(|p| state.catalog.resolve(p))
        .unwrap_or_default();
    if q.mine && email.is_empty() {
        return api_err(StatusCode::UNAUTHORIZED, "login required").into_response();
    }

    let mut sel = SelectQuery::new(
        "id,created_at,problem,language,name,filename,verdict,accepted,passed,total,score,counts,contest_id",
    )
    .order("created_at", true)
    .limit(limit);
    if !wanted_problem.is_empty() {
        sel = sel.eq("problem", &wanted_problem);
    }
    if q.mine {
        sel = sel.eq("user_email", email);
    }
    let rows = match db.select("submissions", sel).await {
        Ok(res) => res.data,
        Err(e) => return db_err_response(e).into_response(),
    };

    let admin = state.is_admin_email(email, auth.user.as_ref()).await;
    let mut extra_admins = HashSet::new();
    if admin && !email.is_empty() {
        extra_admins.insert(email.to_string());
    }
    let disc = state.make_disclosure(true, extra_admins).await;

    let filtered: Vec<Value> = if !q.mine && !admin {
        let hidden = state.hidden_pids().await.unwrap_or_default();
        let contest_rows = match state.contest_policy_rows(false).await {
            Ok(r) => r,
            Err(msg) => return api_err(StatusCode::SERVICE_UNAVAILABLE, msg).into_response(),
        };
        let cmap: HashMap<String, Value> = contest_rows
            .into_iter()
            .filter_map(|r| {
                let id = r.get("id").and_then(|v| v.as_str()).map(String::from)?;
                Some((id, r))
            })
            .collect();
        let vis = !wanted_problem.is_empty()
            && state.visible_to(&wanted_problem, email, auth.user.as_ref()).await;
        rows.into_iter()
            .filter(|r| {
                let p = r.get("problem").and_then(|v| v.as_str()).unwrap_or("");
                let cid = r.get("contest_id").and_then(|v| v.as_str()).unwrap_or("");
                let vis_ok = !hidden.contains(p) || (vis && p == wanted_problem);
                let not_frozen = !contest_result_frozen(cmap.get(cid), r);
                vis_ok && not_frozen
            })
            .collect()
    } else {
        rows
    };

    let pub_rows: Vec<Value> = filtered
        .iter()
        .map(SubmissionDisclosure::<crate::state::SnapshotDisclosureSource>::public_history)
        .collect();
    let mut payload = json!({
        "configured": true,
        "submissions": pub_rows,
    });
    if !wanted_problem.is_empty() && !q.mine {
        let (allowed, reason) = disc.peer_access(email, &wanted_problem, None);
        payload["peer_access"] = json!({"allowed": allowed, "reason": reason});
    }
    Json(payload).into_response()
}

pub async fn history_detail(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Path(sid): Path<String>,
) -> Response {
    let Some(ref u) = auth.user else {
        return api_err(StatusCode::UNAUTHORIZED, "login required").into_response();
    };
    let Some(ref db) = state.db else {
        return api_err(StatusCode::NOT_FOUND, "history not configured").into_response();
    };
    let res = match db
        .select("submissions", SelectQuery::new("*").eq("id", &sid).limit(1))
        .await
    {
        Ok(r) => r,
        Err(e) => return db_err_response(e).into_response(),
    };
    let Some(row) = res.data.into_iter().next() else {
        return api_err(StatusCode::NOT_FOUND, "submission not found").into_response();
    };
    let mut extra_admins = HashSet::new();
    if state.is_admin_email(&u.email, Some(u)).await {
        extra_admins.insert(u.email.clone());
    }
    let owner = row.get("user_email").and_then(|v| v.as_str()).unwrap_or("");
    if state.is_admin_email(owner, None).await {
        extra_admins.insert(owner.to_string());
    }
    let disc = state.make_disclosure(true, extra_admins).await;
    match disc.history_detail(&row, &u.email) {
        Ok(detail) => Json(detail).into_response(),
        Err(exc) => {
            let status = StatusCode::from_u16(exc.status_code).unwrap_or(StatusCode::FORBIDDEN);
            api_err(status, exc.to_string()).into_response()
        }
    }
}

pub async fn create_report(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Json(body): Json<Value>,
) -> Response {
    let Some(ref u) = auth.user else {
        return api_err(StatusCode::UNAUTHORIZED, "login required").into_response();
    };
    let Some(ref db) = state.db else {
        return api_err(StatusCode::NOT_FOUND, "report not configured").into_response();
    };
    let raw_p = body
        .get("problem")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let problem = state.catalog.resolve(raw_p);
    if !state.catalog.all_problems().contains_key(&problem) {
        return api_err(StatusCode::BAD_REQUEST, "unknown problem").into_response();
    }
    let kind = body
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if !matches!(kind, "statement" | "tests" | "other") {
        return api_err(StatusCode::BAD_REQUEST, "bad kind").into_response();
    }
    let message = body
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if !(1..=1000).contains(&message.chars().count()) {
        return api_err(StatusCode::BAD_REQUEST, "message must be 1-1000 characters")
            .into_response();
    }
    let name = state.profile_display_name(&u.email, &u.name).await;
    let row = json!({
        "problem": problem,
        "kind": kind,
        "message": message,
        "user_email": u.email,
        "name": name,
        "status": "open",
    });
    match db.insert("reports", row, true).await {
        Ok(rows) => {
            let id = rows.first().and_then(|r| r.get("id")).cloned().unwrap_or(Value::Null);
            Json(json!({"ok": true, "id": id})).into_response()
        }
        Err(e) => db_err_response(e).into_response(),
    }
}

pub async fn list_reports(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Query(q): Query<ReportsQuery>,
) -> Response {
    let Some(ref u) = auth.user else {
        return api_err(StatusCode::UNAUTHORIZED, "login required").into_response();
    };
    let Some(ref db) = state.db else {
        return Json(json!({"configured": false, "reports": []})).into_response();
    };
    let limit = q.limit.clamp(1, 100);
    let admin = state.is_admin_email(&u.email, Some(u)).await;
    if q.all && !admin {
        return api_err(StatusCode::FORBIDDEN, "admin only").into_response();
    }
    let want_all = q.all && admin;
    let cols = if want_all {
        "id,created_at,problem,kind,message,status,name,user_email"
    } else {
        "id,created_at,problem,kind,message,status,name"
    };
    let mut sel = SelectQuery::new(cols).order("created_at", true).limit(limit);
    if let Some(ref p) = q.problem {
        if !p.is_empty() {
            sel = sel.eq("problem", &state.catalog.resolve(p));
        }
    }
    if !want_all {
        sel = sel.eq("user_email", &u.email);
    }
    match db.select("reports", sel).await {
        Ok(res) => Json(json!({"configured": true, "reports": res.data})).into_response(),
        Err(e) => db_err_response(e).into_response(),
    }
}

pub async fn set_report_status(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Path(rid): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    if !state.is_admin_email(email, auth.user.as_ref()).await {
        return api_err(StatusCode::FORBIDDEN, "admin only").into_response();
    }
    let Some(ref db) = state.db else {
        return api_err(StatusCode::NOT_FOUND, "report not configured").into_response();
    };
    let status = body
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if !matches!(status, "open" | "closed") {
        return api_err(StatusCode::BAD_REQUEST, "bad status").into_response();
    }
    match db
        .update(
            "reports",
            json!({"status": status}),
            vec![Filter::Eq("id".into(), rid)],
        )
        .await
    {
        Ok(_) => Json(json!({"ok": true})).into_response(),
        Err(e) => db_err_response(e).into_response(),
    }
}
