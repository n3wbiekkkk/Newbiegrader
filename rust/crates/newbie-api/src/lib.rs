pub mod plagiarism;
pub mod routes;
pub mod session;
pub mod state;

use axum::extract::DefaultBodyLimit;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderValue, Method};
use axum::middleware;
use axum::routing::{delete, get, post, put};
use axum::Router;
use chrono::Utc;
use newbie_db::DatabaseClient;
use newbie_policy::SubmissionDisclosure;
use newbie_worker::prepare_and_judge;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use tower_http::cors::CorsLayer;
use tower_http::services::{ServeDir, ServeFile};

use crate::routes::{admin, api_unknown, auth, contests, history, judge, problems};
use crate::session::{csrf_origin_mw, security_headers_mw, verified_identity_mw};
use crate::state::{AppState, SnapshotDisclosureSource};

pub fn build_router(state: AppState) -> Router {
    let static_dir = state.static_dir.clone();
    let index_html = static_dir.join("index.html");

    let api_router = Router::new()
        .route("/api/auth/login", get(auth::auth_login))
        .route("/api/auth/callback", get(auth::auth_callback))
        .route("/api/auth/finish", get(auth::auth_finish))
        .route("/api/auth/me", get(auth::auth_me))
        .route("/api/auth/restore", get(auth::auth_restore))
        .route("/api/auth/logout", post(auth::auth_logout))
        .route("/api/auth/register", post(auth::auth_email_request))
        .route("/api/auth/email/request", post(auth::auth_email_request))
        .route("/api/auth/email/verify", post(auth::auth_email_verify))
        .route("/api/auth/password", post(auth::auth_password))
        .route(
            "/api/profile",
            get(auth::get_profile)
                .put(auth::update_profile)
                .delete(auth::delete_profile),
        )
        .route("/api/profile/export", get(auth::export_profile))
        .route("/api/admin/account-audit", get(auth::admin_account_audit))
        .route("/api/health", get(problems::health))
        .route("/api/languages", get(problems::languages))
        .route("/api/problems", get(problems::list_problems))
        .route("/api/home", get(problems::home_preview))
        .route("/api/problems/:pid", get(problems::problem_detail))
        .route(
            "/api/problems/:pid/sample/:name",
            get(problems::problem_sample),
        )
        .route("/api/problems/:pid/pdf", get(problems::problem_pdf))
        .route(
            "/api/problems/:pid/solution",
            get(problems::problem_solution),
        )
        .route(
            "/api/problems/:pid/solution/pdf",
            get(problems::problem_solution_pdf),
        )
        .route("/api/submit", post(judge::submit))
        .route("/api/jobs/:jid", get(judge::job_status))
        .route("/api/version", get(problems::version))
        .route("/api/run", post(judge::run_custom))
        .route("/api/history", get(history::history))
        .route("/api/history/:sid", get(history::history_detail))
        .route("/api/report", post(history::create_report))
        .route("/api/reports", get(history::list_reports))
        .route("/api/reports/:rid", put(history::set_report_status))
        .route(
            "/api/admin/admins",
            get(admin::admin_list_admins).post(admin::admin_add_admin),
        )
        .route(
            "/api/admin/admins/:email",
            delete(admin::admin_remove_admin),
        )
        .route("/api/admin/submissions", get(admin::admin_submissions))
        .route("/api/admin/overview", get(admin::admin_overview))
        .route("/api/stats", get(problems::stats))
        .route(
            "/api/contests",
            get(contests::list_contests).post(contests::upsert_contest),
        )
        .route(
            "/api/contests/:cid",
            get(contests::contest_detail).delete(contests::delete_contest),
        )
        .route(
            "/api/contests/:cid/register",
            post(contests::register_contest).delete(contests::unregister_contest),
        )
        .route(
            "/api/contests/:cid/announcements",
            get(contests::contest_announcements).post(contests::post_announcement),
        )
        .route("/api/admin/rejudge", post(admin::admin_rejudge))
        .route("/api/admin/plagiarism", get(admin::admin_plagiarism))
        .route("/api/*path", get(api_unknown))
        .fallback_service(
            ServeDir::new(&static_dir).not_found_service(ServeFile::new(index_html)),
        )
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            verified_identity_mw,
        ))
        .layer(middleware::from_fn_with_state(state.clone(), csrf_origin_mw))
        .layer(middleware::from_fn(security_headers_mw));

    let app = if !state.cors_origins.is_empty() {
        let origins: Vec<HeaderValue> = state
            .cors_origins
            .iter()
            .filter_map(|o| HeaderValue::from_str(o).ok())
            .collect();
        api_router.layer(
            CorsLayer::new()
                .allow_origin(origins)
                .allow_credentials(true)
                .allow_methods([
                    Method::GET,
                    Method::POST,
                    Method::PUT,
                    Method::PATCH,
                    Method::DELETE,
                    Method::OPTIONS,
                ])
                .allow_headers([CONTENT_TYPE, AUTHORIZATION]),
        )
    } else {
        api_router
    };

    app.with_state(state)
}

pub fn spawn_local_worker(
    state: AppState,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<String>,
) {
    tokio::spawn(async move {
        while let Some(jid) = rx.recv().await {
            let Some(mut job) = state.local_jobs.lock().unwrap().get(&jid).cloned() else {
                continue;
            };
            if let Some(m) = job.as_object_mut() {
                m.insert("status".into(), json!("running"));
                m.insert("started_at".into(), json!(Utc::now().to_rfc3339()));
            }
            state
                .local_jobs
                .lock()
                .unwrap()
                .insert(jid.clone(), job.clone());

            let contests = state.contest_policy_rows(false).await.unwrap_or_default();
            let disc: SubmissionDisclosure<SnapshotDisclosureSource> =
                SnapshotDisclosureSource::build(
                    contests.clone(),
                    Ok(contests),
                    state.catalog.all_problems(),
                    Arc::clone(&state.catalog),
                    state.admin_emails.clone(),
                );
            let completion = prepare_and_judge(
                &job,
                &state.catalog,
                &disc,
                state.db.as_deref(),
                &state.settings,
                false,
                None,
            )
            .await;

            let mut final_job = job.clone();
            if let Some(m) = final_job.as_object_mut() {
                m.insert(
                    "status".into(),
                    json!(if completion.error.is_empty() {
                        "done"
                    } else {
                        "error"
                    }),
                );
                m.insert("error".into(), json!(completion.error));
                m.insert("finished_at".into(), json!(Utc::now().to_rfc3339()));
                if let Some(res) = completion.stored.or(completion.result) {
                    m.insert("result".into(), res);
                }
                m.remove("source");
                m.remove("payload");
            }
            let email = final_job
                .get("user_email")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            state.local_jobs.lock().unwrap().insert(jid.clone(), final_job);
            if !email.is_empty() {
                let mut act = state.local_active.lock().unwrap();
                if let Some(set) = act.get_mut(&email) {
                    set.remove(&jid);
                    if set.is_empty() {
                        act.remove(&email);
                    }
                }
            }
            if let (Some(ref db), Some(sub)) = (&state.db, completion.submission) {
                let target = job.get("target_id").and_then(|v| v.as_str());
                if let Some(tid) = target {
                    let _ = db
                        .update(
                            "submissions",
                            sub,
                            vec![newbie_db::Filter::Eq("id".into(), tid.into())],
                        )
                        .await;
                } else {
                    let _ = db.insert("submissions", sub, true).await;
                }
                state.bust_stats_cache();
            }
        }
    });
}

#[allow(dead_code)]
fn _keep(_: Option<Arc<dyn DatabaseClient>>, _: Value, _: HashSet<String>) {}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use newbie_problems::{ProblemCatalog, ProblemStore};
    use tower::ServiceExt;

    #[tokio::test]
    async fn test_public_and_protected_routes() {
        let store = Arc::new(ProblemStore::new());
        let catalog = Arc::new(ProblemCatalog::new(store, None));
        let state = AppState::from_env(None, catalog, None).unwrap();
        let app = build_router(state);

        let r1 = app
            .clone()
            .oneshot(Request::get("/api/languages").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r1.status(), axum::http::StatusCode::OK);

        let r2 = app
            .clone()
            .oneshot(Request::get("/api/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r2.status(), axum::http::StatusCode::OK);

        let r3 = app
            .clone()
            .oneshot(Request::get("/api/problems").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r3.status(), axum::http::StatusCode::UNAUTHORIZED);

        // Cross-origin POST refused by CSRF
        let r4 = app
            .clone()
            .oneshot(
                Request::post("/api/auth/logout")
                    .header("origin", "https://evil.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r4.status(), axum::http::StatusCode::FORBIDDEN);

        // Same-origin POST logout deletes both ng_session and ng_remember
        let r5 = app
            .oneshot(
                Request::post("/api/auth/logout")
                    .header("origin", "http://127.0.0.1:8000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r5.status(), axum::http::StatusCode::OK);
        let cookies: Vec<String> = r5
            .headers()
            .get_all(axum::http::header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok().map(String::from))
            .collect();
        assert!(
            cookies.iter().any(|c| c.starts_with("ng_session=") && c.to_ascii_lowercase().contains("max-age=0")),
            "expected deleted ng_session in {:?}",
            cookies
        );
        assert!(
            cookies.iter().any(|c| c.starts_with("ng_remember=") && c.to_ascii_lowercase().contains("max-age=0")),
            "expected deleted ng_remember in {:?}",
            cookies
        );
    }
}
