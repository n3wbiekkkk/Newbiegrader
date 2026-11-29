use axum::extract::{Extension, Multipart, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use newbie_core::redaction::sanitize_compile_error;
use newbie_core::{Language, GRADER_VERSION};
use newbie_db::SelectQuery;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::routes::api_err;
use crate::session::RequestAuth;
use crate::state::{contest_window, AppState};

const MAX_CODE_BYTES: usize = 256 * 1024;
const RUN_INPUT_MAX: usize = 64 * 1024;
const RUN_TIMEOUT_MAX: f64 = 5.0;
const RUN_BUDGET: f64 = 30.0;

async fn queue_position_hint(state: &AppState) -> Option<i64> {
    if state.queue_mode != "database" {
        let jobs = state.local_jobs.lock().unwrap();
        let queued = jobs
            .values()
            .filter(|j| j.get("status").and_then(|v| v.as_str()) == Some("queued"))
            .count() as i64;
        return Some(queued);
    }
    let db = state.db.as_ref()?;
    let diag = db.rpc("judge_queue_diagnostics", json!({})).await.ok()?;
    diag.get("queued").and_then(|v| v.as_i64())
}

pub async fn create_job(
    state: &AppState,
    mut row: Value,
    track_active: bool,
) -> Result<Value, (StatusCode, Json<Value>)> {
    if std::env::var("GRADER_ACCEPT_JOBS").unwrap_or_else(|_| "1".into()) != "1" {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": "submission admission is paused"})),
        ));
    }
    let jid = Uuid::new_v4().to_string();
    if let Some(m) = row.as_object_mut() {
        m.insert("id".into(), json!(jid));
        m.insert("status".into(), json!("queued"));
        m.insert("result".into(), Value::Null);
        m.insert("error".into(), json!(""));
        m.insert("created_at".into(), json!(Utc::now().to_rfc3339()));
    }

    if state.queue_mode == "database" {
        let Some(ref db) = state.db else {
            return Err(api_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "judge database unavailable",
            ));
        };
        let is_pg = row.get("kind").and_then(|v| v.as_str()) == Some("playground");
        let (qlim, qwin) = if !track_active {
            (0, 0)
        } else if is_pg {
            (120, 600)
        } else {
            (60, 600)
        };
        let resp = db
            .rpc(
                "judge_queue_admit",
                json!({
                    "p_job": row,
                    "p_queue_max": state.queue_max,
                    "p_track_active": track_active,
                    "p_quota_limit": qlim,
                    "p_quota_window": qwin,
                }),
            )
            .await
            .map_err(|_| api_err(StatusCode::SERVICE_UNAVAILABLE, "judge database unavailable"))?;
        if let Some(err) = resp.get("error").and_then(|v| v.as_str()) {
            let code = resp
                .get("status_code")
                .and_then(|v| v.as_u64())
                .unwrap_or(503) as u16;
            if code == 503 && err.starts_with("judge queue is full") {
                return Err(api_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "คิวตรวจเต็ม กรุณารอสักครู่ก่อนส่งอีกครั้ง",
                ));
            }
            let st = StatusCode::from_u16(code).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
            return Err(api_err(st, err));
        }
        return Ok(resp.get("job").cloned().unwrap_or(row));
    }

    // Local queue mode
    {
        let email = row
            .get("user_email")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mut active = state.local_active.lock().unwrap();
        if track_active && active.get(&email).map(|s| !s.is_empty()).unwrap_or(false) {
            return Err(api_err(
                StatusCode::CONFLICT,
                "you already have a submission judging, please wait",
            ));
        }
        let mut jobs = state.local_jobs.lock().unwrap();
        let depth = jobs
            .values()
            .filter(|j| j.get("status").and_then(|v| v.as_str()) == Some("queued"))
            .count();
        if depth >= state.queue_max {
            return Err(api_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "คิวตรวจเต็ม กรุณารอสักครู่ก่อนส่งอีกครั้ง",
            ));
        }
        jobs.insert(jid.clone(), row.clone());
        if track_active && !email.is_empty() {
            active.entry(email).or_default().insert(jid.clone());
        }
    }
    if let Some(ref tx) = state.local_queue_tx {
        let _ = tx.send(jid);
    }
    Ok(row)
}

async fn read_multipart_fields(mut mp: Multipart) -> Result<(HashMap<String, String>, Option<(String, Vec<u8>)>), Response> {
    let mut fields = HashMap::new();
    let mut file_data: Option<(String, Vec<u8>)> = None;
    while let Ok(Some(field)) = mp.next_field().await {
        let name = field.name().unwrap_or("").to_string();
        if name == "file" {
            let fname = field.file_name().unwrap_or("").to_string();
            let Ok(bytes) = field.bytes().await else {
                return Err(api_err(StatusCode::BAD_REQUEST, "invalid file upload").into_response());
            };
            if !fname.is_empty() || !bytes.is_empty() {
                file_data = Some((fname, bytes.to_vec()));
            }
        } else {
            let Ok(txt) = field.text().await else {
                return Err(api_err(StatusCode::BAD_REQUEST, "invalid form field").into_response());
            };
            fields.insert(name, txt);
        }
    }
    Ok((fields, file_data))
}

fn validate_source(
    language: &str,
    code: &str,
    file_data: Option<(String, Vec<u8>)>,
) -> Result<(String, Option<String>), Response> {
    if !matches!(language, "python" | "c" | "cpp") {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            format!("unsupported language: {}", language),
        )
        .into_response());
    }
    if let Some((fname, raw)) = file_data {
        if raw.len() > MAX_CODE_BYTES {
            return Err(api_err(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("file too large (max {} bytes)", MAX_CODE_BYTES),
            )
            .into_response());
        }
        let Ok(src) = String::from_utf8(raw) else {
            return Err(api_err(StatusCode::BAD_REQUEST, "file must be UTF-8 text").into_response());
        };
        if src.trim().is_empty() {
            return Err(api_err(StatusCode::BAD_REQUEST, "empty submission").into_response());
        }
        return Ok((src, if fname.is_empty() { None } else { Some(fname) }));
    }
    if code.trim().is_empty() {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "submit code as text (code field) or attach a file (file field)",
        )
        .into_response());
    }
    if code.len() > MAX_CODE_BYTES {
        return Err(api_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("code too large (max {} bytes)", MAX_CODE_BYTES),
        )
        .into_response());
    }
    Ok((code.to_string(), None))
}

use std::collections::HashMap;

pub async fn submit(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    mp: Multipart,
) -> Response {
    let Some(ref u) = auth.user else {
        return api_err(StatusCode::UNAUTHORIZED, "login first").into_response();
    };
    let (fields, file_data) = match read_multipart_fields(mp).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let problem = fields.get("problem").map(String::as_str).unwrap_or("");
    let language = fields.get("language").map(String::as_str).unwrap_or("");
    let code = fields.get("code").map(String::as_str).unwrap_or("");
    let contest = fields.get("contest").map(String::as_str).unwrap_or("");
    if problem.is_empty() || language.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "problem and language required").into_response();
    }

    state.catalog.maybe_spawn_refresh();
    let meta = match state.catalog.metadata(problem).await {
        Ok(m) => m,
        Err(_) => {
            return api_err(StatusCode::NOT_FOUND, format!("unknown problem: {}", problem))
                .into_response()
        }
    };
    if !state.visible_to(&meta.pid, &u.email, Some(u)).await {
        return api_err(StatusCode::NOT_FOUND, format!("unknown problem: {}", problem))
            .into_response();
    }

    let mut contest_obj: Option<Value> = None;
    if !contest.is_empty() {
        let Some(ref db) = state.db else {
            return api_err(StatusCode::NOT_FOUND, "contests not configured").into_response();
        };
        let Ok(res) = db
            .select("contests", SelectQuery::new("*").eq("id", contest).limit(1))
            .await
        else {
            return api_err(StatusCode::NOT_FOUND, "unknown contest").into_response();
        };
        let Some(c_row) = res.data.into_iter().next() else {
            return api_err(StatusCode::NOT_FOUND, "unknown contest").into_response();
        };
        let listed = c_row
            .get("problems")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter().any(|x| {
                    let tok = x
                        .as_str()
                        .map(String::from)
                        .or_else(|| x.as_i64().map(|n| n.to_string()))
                        .unwrap_or_default();
                    state.catalog.resolve(&tok) == meta.pid
                })
            })
            .unwrap_or(false);
        if !listed {
            return api_err(StatusCode::BAD_REQUEST, "problem is not part of this contest")
                .into_response();
        }
        if !state.is_admin_email(&u.email, Some(u)).await {
            if contest_window(&c_row) != "running" {
                return api_err(
                    StatusCode::FORBIDDEN,
                    "contest is not running (starts later or ended)",
                )
                .into_response();
            }
            let reg_res = db
                .select(
                    "contest_registrations",
                    SelectQuery::new("user_email")
                        .eq("contest_id", contest)
                        .eq("user_email", &u.email)
                        .limit(1),
                )
                .await;
            let registered = reg_res.map(|r| !r.data.is_empty()).unwrap_or(false);
            if !registered {
                return api_err(
                    StatusCode::FORBIDDEN,
                    "ยังไม่ได้ลงทะเบียนคอนเทสต์นี้ — กด Register ในหน้าคอนเทสต์ก่อน",
                )
                .into_response();
            }
        }
        contest_obj = Some(c_row);
    }

    let (source, filename) = match validate_source(language, code, file_data) {
        Ok(v) => v,
        Err(r) => return r,
    };

    let mut extra_admins = HashSet::new();
    if u.db_admin {
        extra_admins.insert(u.email.clone());
    }
    let (display, disc) = tokio::join!(
        state.profile_display_name(&u.email, &u.name),
        state.make_disclosure(false, extra_admins),
    );
    let reveal = disc.admission_reveal(contest_obj.as_ref(), &u.email, &meta.pid);
    let th = if state.problem_source == "supabase" {
        state.catalog.cached_hash(&meta.pid).unwrap_or_default()
    } else {
        state.catalog.tests_hash(&meta.pid).await
    };
    if th.is_empty() {
        return api_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "problem version unavailable",
        )
        .into_response();
    }

    let job_row = json!({
        "kind": "submit",
        "user_email": u.email,
        "name": display.chars().take(50).collect::<String>(),
        "problem": meta.pid,
        "language": language,
        "filename": filename,
        "contest_id": contest_obj.as_ref().and_then(|c| c.get("id")).cloned().unwrap_or(Value::Null),
        "source": source,
        "reveal": reveal,
        "tests_hash": th,
        "grader_version": GRADER_VERSION,
    });

    let job = match create_job(&state, job_row, true).await {
        Ok(j) => j,
        Err(e) => return e.into_response(),
    };
    let queued_ahead = queue_position_hint(&state).await;
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "job_id": job["id"],
            "status": "queued",
            "problem": meta.pid,
            "samples": meta.samples.len(),
            "queued_ahead": queued_ahead,
        })),
    )
        .into_response()
}

pub async fn load_job(state: &AppState, jid: &str) -> Result<Option<Value>, Response> {
    if state.queue_mode != "database" {
        if let Some(j) = state.local_jobs.lock().unwrap().get(jid).cloned() {
            return Ok(Some(j));
        }
    }
    let Some(ref db) = state.db else {
        if state.queue_mode == "database" {
            return Err(api_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "judge database unavailable",
            )
            .into_response());
        }
        return Ok(None);
    };
    let q = SelectQuery::new(
        "id,status,problem,kind,user_email,error,result,created_at,started_at,finished_at,worker_id,attempt,contest_id,tests_hash,grader_version,reveal",
    )
    .eq("id", jid)
    .limit(1);
    let res = db.select("judge_jobs", q).await.map_err(|_| {
        api_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "judge database unavailable",
        )
        .into_response()
    })?;
    Ok(res.data.into_iter().next())
}

pub async fn job_status(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Path(jid): Path<String>,
) -> Response {
    let Some(ref u) = auth.user else {
        return api_err(StatusCode::UNAUTHORIZED, "login required").into_response();
    };
    let job = match load_job(&state, &jid).await {
        Ok(Some(j)) => j,
        Ok(None) => return api_err(StatusCode::NOT_FOUND, "unknown job").into_response(),
        Err(resp) => return resp,
    };
    let owner = job.get("user_email").and_then(|v| v.as_str()).unwrap_or("");
    if owner != u.email && !state.is_admin_email(&u.email, Some(u)).await {
        return api_err(StatusCode::NOT_FOUND, "unknown job").into_response();
    }
    let status = job
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("queued");
    let mut extra_admins = HashSet::new();
    if u.db_admin {
        extra_admins.insert(u.email.clone());
    }
    let disc = state.make_disclosure(false, extra_admins).await;
    let result = disc.job_result(&job);
    let queued_ahead = if status == "queued" {
        queue_position_hint(&state).await
    } else {
        Some(0)
    };
    Json(json!({
        "id": jid,
        "status": status,
        "problem": job.get("problem").and_then(|v| v.as_str()).unwrap_or(""),
        "kind": job.get("kind").and_then(|v| v.as_str()).unwrap_or("submit"),
        "error": job.get("error").and_then(|v| v.as_str()).unwrap_or(""),
        "queued_ahead": queued_ahead,
        "result": result,
        "created_at": job.get("created_at"),
        "started_at": job.get("started_at"),
        "finished_at": job.get("finished_at"),
    }))
    .into_response()
}

pub async fn run_custom(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    mp: Multipart,
) -> Response {
    let Some(ref u) = auth.user else {
        return api_err(StatusCode::UNAUTHORIZED, "login first").into_response();
    };
    let (fields, file_data) = match read_multipart_fields(mp).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let language = fields.get("language").map(String::as_str).unwrap_or("");
    let code = fields.get("code").map(String::as_str).unwrap_or("");
    let input = fields.get("input").map(String::as_str).unwrap_or("");
    let problem = fields.get("problem").map(String::as_str).unwrap_or("");
    let time_limit: f64 = fields
        .get("time_limit")
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);

    if Language::from_name(language).is_none() {
        return api_err(StatusCode::BAD_REQUEST, "unsupported language").into_response();
    }
    let mut prob_meta = None;
    if !problem.is_empty() {
        let Ok(m) = state.catalog.metadata(problem).await else {
            return api_err(StatusCode::NOT_FOUND, format!("unknown problem: {}", problem))
                .into_response();
        };
        if !state.visible_to(&m.pid, &u.email, Some(u)).await {
            return api_err(StatusCode::NOT_FOUND, format!("unknown problem: {}", problem))
                .into_response();
        }
        prob_meta = Some(m);
    }
    let (source, _) = match validate_source(language, code, file_data) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if input.len() > RUN_INPUT_MAX {
        return api_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("input too large (max {} bytes)", RUN_INPUT_MAX),
        )
        .into_response();
    }
    let tl = if time_limit > 0.0 && time_limit <= RUN_TIMEOUT_MAX {
        time_limit
    } else if let Some(ref p) = prob_meta {
        p.time_limit.min(RUN_TIMEOUT_MAX)
    } else {
        2.0_f64.min(RUN_TIMEOUT_MAX)
    };
    let mem = prob_meta.as_ref().map(|p| p.memory_limit).unwrap_or(256);
    let job_row = json!({
        "kind": "playground",
        "user_email": u.email,
        "problem": prob_meta.as_ref().map(|p| p.pid.as_str()).unwrap_or(""),
        "language": language,
        "source": source,
        "payload": {
            "stdin_data": input,
            "time_limit": tl,
            "memory_mb": mem,
        },
    });
    let job = match create_job(&state, job_row, true).await {
        Ok(j) => j,
        Err(e) => return e.into_response(),
    };
    let jid = job["id"].as_str().unwrap_or("").to_string();
    let deadline = Instant::now()
        + Duration::from_secs_f64(state.overall_timeout_s + RUN_BUDGET + tl);
    let mut delay_s = 0.2_f64;
    while Instant::now() < deadline {
        match load_job(&state, &jid).await {
            Ok(Some(cur)) => {
                let st = cur.get("status").and_then(|v| v.as_str()).unwrap_or("");
                if st == "done" {
                    return Json(cur.get("result").cloned().unwrap_or(Value::Null)).into_response();
                }
                if st == "error" {
                    let err = cur
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("internal run error");
                    let code = if err.contains("timed out") {
                        StatusCode::GATEWAY_TIMEOUT
                    } else {
                        StatusCode::INTERNAL_SERVER_ERROR
                    };
                    return api_err(code, sanitize_compile_error(err)).into_response();
                }
            }
            Ok(None) => {}
            Err(resp) => return resp,
        }
        tokio::time::sleep(Duration::from_secs_f64(delay_s)).await;
        delay_s = (delay_s * 1.3).min(1.5);
    }
    api_err(StatusCode::GATEWAY_TIMEOUT, "run timed out waiting for judge").into_response()
}
