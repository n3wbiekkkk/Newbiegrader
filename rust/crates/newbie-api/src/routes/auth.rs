use axum::extract::{Extension, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_DISPOSITION, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Json;
use cookie::SameSite;
use newbie_db::SelectQuery;
use newbie_policy::{
    normalize_email, request_code, verify_code, AccountDeletion, EmailAuthError,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::time::Duration;

use crate::routes::api_err;
use crate::session::{
    browser_session_hashes, build_delete_cookie, build_set_cookie, client_ip, constant_time_eq,
    dummy_verify, encode_session_cookie, generate_token_16, generate_token_32, hash_password,
    session_hash, sign_payload, unix_now, verify_password, verify_payload, EmailChallenge,
    RequestAuth, SessionData, OAUTH_BINDING_COOKIE, REMEMBER_COOKIE_NAME, REMEMBER_MAX_AGE_SECS,
    SESSION_COOKIE_NAME, SESSION_MAX_AGE_SECS,
};
use crate::state::{db_err_response, AppState};

#[derive(Deserialize)]
pub struct LoginQuery {
    #[serde(default = "default_next")]
    next: String,
    #[serde(default)]
    remember: bool,
}

fn default_next() -> String {
    "#/".into()
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    #[serde(default)]
    code: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    error: String,
}

#[derive(Deserialize)]
pub struct FinishQuery {
    #[serde(default)]
    token: String,
    #[serde(default = "default_next")]
    next: String,
}

fn set_session_cookie_header(resp: &mut Response, state: &AppState, session: &SessionData) {
    let cookie_val = if session.is_empty() {
        build_delete_cookie(
            SESSION_COOKIE_NAME,
            "/",
            state.cookie_secure,
            state.cookie_samesite,
        )
    } else {
        let encoded = encode_session_cookie(&state.session_secret, session);
        build_set_cookie(
            SESSION_COOKIE_NAME,
            encoded,
            SESSION_MAX_AGE_SECS,
            "/",
            state.cookie_secure,
            state.cookie_samesite,
        )
    };
    resp.headers_mut().append(SET_COOKIE, cookie_val);
}

fn set_remember_cookie_header(
    resp: &mut Response,
    state: &AppState,
    token: &str,
    remember: bool,
) {
    if remember {
        let signed = sign_payload(&state.session_secret, "remember-me-v3", &json!({"sid": token}));
        resp.headers_mut().append(
            SET_COOKIE,
            build_set_cookie(
                REMEMBER_COOKIE_NAME,
                signed,
                REMEMBER_MAX_AGE_SECS,
                "/",
                state.cookie_secure,
                SameSite::Lax,
            ),
        );
    } else {
        resp.headers_mut().append(
            SET_COOKIE,
            build_delete_cookie(
                REMEMBER_COOKIE_NAME,
                "/",
                state.cookie_secure,
                SameSite::Lax,
            ),
        );
    }
}

async fn start_web_session(
    state: &AppState,
    previous: &[String],
    email: &str,
    auth_version: i64,
    remember: bool,
    pending: bool,
    provider: &str,
    picture: &str,
) -> Result<String, (StatusCode, Json<Value>)> {
    let Some(ref db) = state.db else {
        return Err(api_err(StatusCode::SERVICE_UNAVAILABLE, "identity service unavailable"));
    };
    let token = generate_token_32();
    let res = db
        .rpc(
            "auth_session_start",
            json!({
                "p_token_hash": session_hash(&token),
                "p_email": email,
                "p_auth_version": auth_version,
                "p_remember": remember,
                "p_pending": pending,
                "p_provider": provider,
                "p_picture": picture.chars().take(2048).collect::<String>(),
                "p_previous": previous,
            }),
        )
        .await
        .map_err(|_| api_err(StatusCode::SERVICE_UNAVAILABLE, "identity service unavailable"))?;
    if res.get("valid").and_then(|v| v.as_bool()) != Some(true) {
        return Err(api_err(StatusCode::UNAUTHORIZED, "please sign in again"));
    }
    Ok(token)
}

async fn revoke_browser_sessions(
    state: &AppState,
    auth: &RequestAuth,
) -> Result<(), (StatusCode, Json<Value>)> {
    let hashes = browser_session_hashes(auth);
    if hashes.is_empty() {
        return Ok(());
    }
    let Some(ref db) = state.db else {
        return Err(api_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "logout unavailable; please retry",
        ));
    };
    let res = db
        .rpc("auth_session_revoke", json!({"p_token_hashes": hashes}))
        .await
        .map_err(|_| {
            api_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "logout unavailable; please retry",
            )
        })?;
    if res.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        return Err(api_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "logout unavailable; please retry",
        ));
    }
    Ok(())
}

pub async fn auth_login(
    State(state): State<AppState>,
    Extension(mut auth): Extension<RequestAuth>,
    Query(q): Query<LoginQuery>,
) -> Response {
    if state.google_client_id.is_empty() {
        return api_err(StatusCode::INTERNAL_SERVER_ERROR, "google oauth not configured")
            .into_response();
    }
    let next = if q.next.starts_with("#/") {
        q.next
    } else {
        "#/".into()
    };
    let oauth_state = generate_token_16();
    let binding = generate_token_32();
    auth.session.oauth_state = Some(oauth_state.clone());
    auth.session.oauth_next = Some(next);
    auth.session.oauth_remember = Some(q.remember);
    auth.session.oauth_browser_hash = Some(session_hash(&binding));

    let auth_url = url::Url::parse_with_params(
        "https://accounts.google.com/o/oauth2/v2/auth",
        &[
            ("client_id", state.google_client_id.as_str()),
            ("redirect_uri", state.google_redirect_uri.as_str()),
            ("response_type", "code"),
            ("scope", "openid email profile"),
            ("state", oauth_state.as_str()),
            ("prompt", "select_account"),
        ],
    )
    .unwrap();

    let mut resp = Redirect::temporary(auth_url.as_str()).into_response();
    set_session_cookie_header(&mut resp, &state, &auth.session);
    resp.headers_mut().append(
        SET_COOKIE,
        build_set_cookie(
            OAUTH_BINDING_COOKIE,
            binding,
            600,
            "/api/auth/",
            state.cookie_secure,
            SameSite::Lax,
        ),
    );
    resp
}

pub async fn auth_callback(
    State(state): State<AppState>,
    Extension(mut auth): Extension<RequestAuth>,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let fail_url = format!("{}/#/?login=failed", state.frontend_url);
    let browser_hash = auth.session.oauth_browser_hash.clone().unwrap_or_default();
    let expected_state = auth.session.oauth_state.clone().unwrap_or_default();
    let valid_bhash = browser_hash.len() == 64 && browser_hash.bytes().all(|b| b.is_ascii_hexdigit());
    if !q.error.is_empty() || q.code.is_empty() || q.state.is_empty() || q.state != expected_state || !valid_bhash {
        return Redirect::temporary(&fail_url).into_response();
    }
    auth.session.oauth_state = None;

    let http = reqwest::Client::builder()
        .use_rustls_tls()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap();
    let tok_res = http
        .post("https://oauth2.googleapis.com/token")
        .form(&[
            ("client_id", state.google_client_id.as_str()),
            ("client_secret", state.google_client_secret.as_str()),
            ("code", q.code.as_str()),
            ("grant_type", "authorization_code"),
            ("redirect_uri", state.google_redirect_uri.as_str()),
        ])
        .send()
        .await;
    let Ok(tok_resp) = tok_res else {
        return Redirect::temporary(&fail_url).into_response();
    };
    let Ok(tok_json) = tok_resp.json::<Value>().await else {
        return Redirect::temporary(&fail_url).into_response();
    };
    let Some(access) = tok_json.get("access_token").and_then(|v| v.as_str()) else {
        return Redirect::temporary(&fail_url).into_response();
    };
    let Ok(ui_resp) = http
        .get("https://www.googleapis.com/oauth2/v3/userinfo")
        .bearer_auth(access)
        .send()
        .await
    else {
        return Redirect::temporary(&fail_url).into_response();
    };
    let Ok(info) = ui_resp.json::<Value>().await else {
        return Redirect::temporary(&fail_url).into_response();
    };
    if info.get("email_verified").and_then(|v| v.as_bool()) != Some(true) {
        return Redirect::temporary(&fail_url).into_response();
    }
    let raw_email = info.get("email").and_then(|v| v.as_str()).unwrap_or("");
    let sub = info.get("sub").and_then(|v| v.as_str()).unwrap_or("");
    if raw_email.is_empty() || sub.is_empty() {
        return Redirect::temporary(&fail_url).into_response();
    }
    let Ok(email) = normalize_email(raw_email) else {
        return Redirect::temporary(&fail_url).into_response();
    };
    let domain = email.split('@').nth(1).unwrap_or("");
    let hd = info.get("hd").and_then(|v| v.as_str()).unwrap_or("");
    if !email.ends_with("@gmail.com") && hd != domain {
        let link_url = format!("{}/#/login?email_proof=required", state.frontend_url);
        return Redirect::temporary(&link_url).into_response();
    }

    let Some(ref db) = state.db else {
        let link_url = format!("{}/#/login?email_proof=required", state.frontend_url);
        return Redirect::temporary(&link_url).into_response();
    };
    let name: String = info
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or(&email)
        .chars()
        .take(50)
        .collect();
    let Ok(identity) = db
        .rpc(
            "auth_google_identity",
            json!({"p_email": email, "p_subject": sub, "p_name": name}),
        )
        .await
    else {
        let link_url = format!("{}/#/login?email_proof=required", state.frontend_url);
        return Redirect::temporary(&link_url).into_response();
    };
    if identity.get("link_required").and_then(|v| v.as_bool()) == Some(true) {
        let link_url = format!("{}/#/login?email_proof=required", state.frontend_url);
        return Redirect::temporary(&link_url).into_response();
    }
    let auth_ver = identity
        .get("auth_version")
        .and_then(|v| v.as_i64())
        .unwrap_or(1);
    let picture = info.get("picture").and_then(|v| v.as_str()).unwrap_or("");
    let remember = auth.session.oauth_remember == Some(true);
    let prev = browser_session_hashes(&auth);
    let Ok(sid) = start_web_session(
        &state,
        &prev,
        &email,
        auth_ver,
        remember,
        true,
        "google",
        picture,
    )
    .await
    else {
        let link_url = format!("{}/#/login?email_proof=required", state.frontend_url);
        return Redirect::temporary(&link_url).into_response();
    };

    let next_url = auth
        .session
        .oauth_next
        .filter(|s| s.starts_with("#/"))
        .unwrap_or_else(|| "#/".into());
    let token = sign_payload(
        &state.session_secret,
        "login-once-v3",
        &json!({
            "sid": sid,
            "remember": remember,
            "browser_hash": browser_hash,
        }),
    );
    let finish_url = url::Url::parse_with_params(
        &format!("{}/api/auth/finish", state.frontend_url),
        &[("token", token.as_str()), ("next", next_url.as_str())],
    )
    .unwrap();
    let mut resp = Redirect::temporary(finish_url.as_str()).into_response();
    set_session_cookie_header(&mut resp, &state, &SessionData::default());
    resp
}

pub async fn auth_finish(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    headers: HeaderMap,
    Query(q): Query<FinishQuery>,
) -> Response {
    let fail_url = format!("{}/#/?login=failed", state.frontend_url);
    let Some(data) = verify_payload(&state.session_secret, "login-once-v3", &q.token, 300) else {
        return Redirect::temporary(&fail_url).into_response();
    };
    let sid = data.get("sid").and_then(|v| v.as_str()).unwrap_or("");
    let browser_hash = data
        .get("browser_hash")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let supplied_tok = crate::session::extract_cookie(&headers, OAUTH_BINDING_COOKIE)
        .unwrap_or_default();
    let supplied_hash = session_hash(&supplied_tok);
    if browser_hash.len() != 64
        || supplied_hash.is_empty()
        || !constant_time_eq(browser_hash.as_bytes(), supplied_hash.as_bytes())
    {
        return Redirect::temporary(&fail_url).into_response();
    }

    let prev = browser_session_hashes(&auth);
    let Ok(Some(_user)) = state.verify_session_rpc(sid, "finish", &prev).await else {
        return Redirect::temporary(&fail_url).into_response();
    };
    let next = if q.next.starts_with("#/") {
        q.next
    } else {
        "#/".into()
    };
    let target = format!("{}/#/{}", state.frontend_url, next.trim_start_matches("#/"));
    let mut new_sess = SessionData::default();
    new_sess.auth_session = Some(sid.to_string());
    let remember = data.get("remember").and_then(|v| v.as_bool()) == Some(true);

    let mut resp = Redirect::temporary(&target).into_response();
    set_session_cookie_header(&mut resp, &state, &new_sess);
    set_remember_cookie_header(&mut resp, &state, sid, remember);
    resp.headers_mut().append(
        SET_COOKIE,
        build_delete_cookie(
            OAUTH_BINDING_COOKIE,
            "/api/auth/",
            state.cookie_secure,
            SameSite::Lax,
        ),
    );
    resp
}

pub async fn auth_me(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
) -> Json<Value> {
    let mut profile = json!({"display_name": "", "default_language": ""});
    let email = auth
        .user
        .as_ref()
        .map(|u| u.email.as_str())
        .unwrap_or("");
    if let (Some(u), Some(ref db)) = (&auth.user, &state.db) {
        let q = SelectQuery::new("display_name,default_language")
            .eq("user_email", &u.email)
            .limit(1);
        if let Ok(res) = db.select("profiles", q).await {
            if let Some(row) = res.data.first() {
                profile["display_name"] = json!(row
                    .get("display_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""));
                profile["default_language"] = json!(row
                    .get("default_language")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""));
            }
        }
    }
    let is_admin = state.is_admin_email(email, auth.user.as_ref()).await;
    let user_json = auth.user.as_ref().map(|u| {
        json!({
            "email": u.email,
            "name": u.name,
            "picture": u.picture,
            "provider": u.provider,
            "auth_version": u.auth_version,
        })
    });
    Json(json!({
        "user": user_json,
        "is_admin": is_admin,
        "profile": profile,
        "profile_configured": state.db.is_some(),
        "restore_available": !auth.remember_token.is_empty(),
    }))
}

pub async fn auth_restore(
    State(state): State<AppState>,
    Extension(mut auth): Extension<RequestAuth>,
) -> Response {
    if auth.user.is_some() {
        return Json(json!({"ok": true, "restored": false})).into_response();
    }
    if auth.remember_token.is_empty() {
        return Json(json!({"ok": true, "restored": false})).into_response();
    }
    let sid = auth.remember_token.clone();
    match state.verify_session_rpc(&sid, "remember", &[]).await {
        Ok(Some(_)) => {
            auth.session.auth_session = Some(sid);
            let mut resp = Json(json!({"ok": true, "restored": true})).into_response();
            set_session_cookie_header(&mut resp, &state, &auth.session);
            resp
        }
        _ => Json(json!({"ok": true, "restored": false})).into_response(),
    }
}

pub async fn auth_logout(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
) -> Response {
    if let Err(err) = revoke_browser_sessions(&state, &auth).await {
        return err.into_response();
    }
    let mut resp = Json(json!({"ok": true})).into_response();
    set_session_cookie_header(&mut resp, &state, &SessionData::default());
    set_remember_cookie_header(&mut resp, &state, "", false);
    resp
}

pub async fn auth_email_request(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let Some(ref db) = state.db else {
        return api_err(StatusCode::NOT_FOUND, "accounts not configured").into_response();
    };
    let raw_email = body.get("email").and_then(|v| v.as_str()).unwrap_or("");
    let Ok(email) = normalize_email(raw_email) else {
        return api_err(StatusCode::BAD_REQUEST, "bad email").into_response();
    };
    if state.is_admin_email(&email, auth.user.as_ref()).await {
        return api_err(StatusCode::FORBIDDEN, "this email is reserved; use Google")
            .into_response();
    }
    if state.supabase_auth_key.is_empty() {
        return api_err(StatusCode::SERVICE_UNAVAILABLE, "email verification unavailable")
            .into_response();
    }

    let ip = client_ip(&state, &headers, None);
    let email_key = hex::encode(Sha256::digest(email.as_bytes()));
    let net_key = hex::encode(Sha256::digest(ip.as_bytes()));
    let Ok(budget) = db
        .rpc(
            "auth_email_budget",
            json!({"p_email_key": email_key, "p_network_key": net_key, "p_action": "request"}),
        )
        .await
    else {
        return api_err(StatusCode::SERVICE_UNAVAILABLE, "identity service unavailable")
            .into_response();
    };
    if budget.get("allowed").and_then(|v| v.as_bool()) != Some(true) {
        let ra = budget
            .get("retry_after")
            .and_then(|v| v.as_u64())
            .unwrap_or(60)
            .max(1);
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("Retry-After", ra.to_string())],
            Json(json!({"detail": "too many attempts, please wait"})),
        )
            .into_response();
    }

    let Ok(allowed) = db
        .rpc("account_auth_allowed", json!({"p_email": email}))
        .await
    else {
        return api_err(StatusCode::SERVICE_UNAVAILABLE, "identity service unavailable")
            .into_response();
    };
    if allowed.get("allowed").and_then(|v| v.as_bool()) != Some(true) {
        return api_err(StatusCode::FORBIDDEN, "บัญชีนี้อยู่ในช่วงลบ กรุณาติดต่อผู้ดูแล")
            .into_response();
    }

    if let Err(err) = revoke_browser_sessions(&state, &auth).await {
        return err.into_response();
    }

    match request_code(db.supabase_url(), &state.supabase_auth_key, &email).await {
        Ok(()) => {}
        Err(EmailAuthError::RateLimited { retry_after }) => {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [("Retry-After", retry_after.to_string())],
                Json(json!({"detail": "มีผู้ขอรหัสยืนยันจำนวนมาก กรุณารอสักครู่แล้วขอรหัสใหม่"})),
            )
                .into_response();
        }
        Err(_) => {
            return api_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "email verification unavailable",
            )
            .into_response();
        }
    }

    let mut new_sess = SessionData::default();
    new_sess.email_challenge = Some(EmailChallenge {
        email,
        issued_at: unix_now(),
    });
    let mut resp = (
        StatusCode::ACCEPTED,
        Json(json!({
            "ok": true,
            "verification_required": true,
            "message": "check your email for a verification code",
        })),
    )
        .into_response();
    set_session_cookie_header(&mut resp, &state, &new_sess);
    set_remember_cookie_header(&mut resp, &state, "", false);
    resp
}

pub async fn auth_email_verify(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let Some(ref db) = state.db else {
        return api_err(StatusCode::NOT_FOUND, "accounts not configured").into_response();
    };
    if state.supabase_auth_key.is_empty() {
        return api_err(StatusCode::SERVICE_UNAVAILABLE, "email verification unavailable")
            .into_response();
    }
    let raw_email = body.get("email").and_then(|v| v.as_str()).unwrap_or("");
    let Ok(email) = normalize_email(raw_email) else {
        return api_err(StatusCode::BAD_REQUEST, "bad email").into_response();
    };
    if state.is_admin_email(&email, auth.user.as_ref()).await {
        return api_err(StatusCode::FORBIDDEN, "this email is reserved; use Google")
            .into_response();
    }
    let Some(ref ch) = auth.session.email_challenge else {
        return api_err(StatusCode::BAD_REQUEST, "request a new verification code").into_response();
    };
    let age = unix_now() - ch.issued_at;
    if ch.email != email || !(0..=600).contains(&age) {
        return api_err(StatusCode::BAD_REQUEST, "request a new verification code").into_response();
    }
    let Some(password) = body.get("password").and_then(|v| v.as_str()) else {
        return api_err(StatusCode::BAD_REQUEST, "password must be 8-128 characters")
            .into_response();
    };
    if !(8..=128).contains(&password.len()) {
        return api_err(StatusCode::BAD_REQUEST, "password must be 8-128 characters")
            .into_response();
    }

    let ip = client_ip(&state, &headers, None);
    let email_key = hex::encode(Sha256::digest(email.as_bytes()));
    let net_key = hex::encode(Sha256::digest(ip.as_bytes()));
    let Ok(budget) = db
        .rpc(
            "auth_email_budget",
            json!({"p_email_key": email_key, "p_network_key": net_key, "p_action": "verify"}),
        )
        .await
    else {
        return api_err(StatusCode::SERVICE_UNAVAILABLE, "identity service unavailable")
            .into_response();
    };
    if budget.get("allowed").and_then(|v| v.as_bool()) != Some(true) {
        let ra = budget
            .get("retry_after")
            .and_then(|v| v.as_u64())
            .unwrap_or(60)
            .max(1);
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("Retry-After", ra.to_string())],
            Json(json!({"detail": "too many attempts, please wait"})),
        )
            .into_response();
    }

    let code = body.get("code").and_then(|v| v.as_str()).unwrap_or("");
    if code.len() != 8 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return api_err(StatusCode::BAD_REQUEST, "invalid or expired verification code")
            .into_response();
    }
    let subject = match verify_code(db.supabase_url(), &state.supabase_auth_key, &email, code).await
    {
        Ok(s) => s,
        Err(EmailAuthError::InvalidCode) => {
            return api_err(StatusCode::BAD_REQUEST, "invalid or expired verification code")
                .into_response();
        }
        Err(EmailAuthError::RateLimited { retry_after }) => {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [("Retry-After", retry_after.to_string())],
                Json(json!({"detail": "ตรวจรหัสยืนยันถี่เกินไป กรุณารอสักครู่แล้วลองใหม่"})),
            )
                .into_response();
        }
        Err(_) => {
            return api_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "email verification unavailable",
            )
            .into_response();
        }
    };

    let pw_copy = password.to_string();
    let pw_hash = tokio::task::spawn_blocking(move || hash_password(&pw_copy))
        .await
        .unwrap();
    let name: String = body
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| email.split('@').next().unwrap_or(&email))
        .chars()
        .take(50)
        .collect();

    let Ok(mut user_obj) = db
        .rpc(
            "auth_email_complete",
            json!({
                "p_email": email,
                "p_subject": subject,
                "p_password_hash": pw_hash,
                "p_name": name,
            }),
        )
        .await
    else {
        return api_err(StatusCode::SERVICE_UNAVAILABLE, "identity service unavailable")
            .into_response();
    };
    if let Some(m) = user_obj.as_object_mut() {
        m.insert("provider".into(), json!("password"));
        m.insert("picture".into(), json!(""));
    }
    let auth_version = user_obj
        .get("auth_version")
        .and_then(|v| v.as_i64())
        .unwrap_or(1);
    let remember = body.get("remember").and_then(|v| v.as_bool()) == Some(true);
    let prev = browser_session_hashes(&auth);
    let sid = match start_web_session(
        &state,
        &prev,
        &email,
        auth_version,
        remember,
        false,
        "password",
        "",
    )
    .await
    {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };

    let mut new_sess = SessionData::default();
    new_sess.auth_session = Some(sid.clone());
    let mut resp = Json(json!({"ok": true, "user": user_obj})).into_response();
    set_session_cookie_header(&mut resp, &state, &new_sess);
    set_remember_cookie_header(&mut resp, &state, &sid, remember);
    resp
}

pub async fn auth_password(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let Some(ref db) = state.db else {
        return api_err(StatusCode::NOT_FOUND, "accounts not configured").into_response();
    };
    let raw_email = body.get("email").and_then(|v| v.as_str()).unwrap_or("");
    let Ok(email) = normalize_email(raw_email) else {
        return api_err(StatusCode::BAD_REQUEST, "bad email").into_response();
    };
    let Some(password) = body.get("password").and_then(|v| v.as_str()) else {
        return api_err(StatusCode::UNAUTHORIZED, "wrong email or password").into_response();
    };
    if !(8..=128).contains(&password.len()) {
        return api_err(StatusCode::UNAUTHORIZED, "wrong email or password").into_response();
    }

    let ip = client_ip(&state, &headers, None);
    if let Err((retry, msg)) = state.rate_limiter.check_login(&ip, &email) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("Retry-After", retry.to_string())],
            Json(json!({"detail": msg})),
        )
            .into_response();
    }

    let q = SelectQuery::new("email,name,password_hash,email_verified_at,auth_version")
        .eq("email", &email)
        .limit(1);
    let Ok(res) = db.select("users", q).await else {
        return api_err(StatusCode::SERVICE_UNAVAILABLE, "identity service unavailable")
            .into_response();
    };
    let Some(account) = res.data.into_iter().next() else {
        let pw = password.to_string();
        let _ = tokio::task::spawn_blocking(move || dummy_verify(&pw)).await;
        return api_err(StatusCode::UNAUTHORIZED, "wrong email or password").into_response();
    };
    let stored = account
        .get("password_hash")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if stored.is_empty() {
        let pw = password.to_string();
        let _ = tokio::task::spawn_blocking(move || dummy_verify(&pw)).await;
        return api_err(StatusCode::UNAUTHORIZED, "wrong email or password").into_response();
    }
    let pw = password.to_string();
    let ok = tokio::task::spawn_blocking(move || verify_password(&pw, &stored))
        .await
        .unwrap_or(false);
    if !ok {
        return api_err(StatusCode::UNAUTHORIZED, "wrong email or password").into_response();
    }
    let verified_at = account
        .get("email_verified_at")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let auth_version = account
        .get("auth_version")
        .and_then(|v| v.as_i64())
        .filter(|&v| v > 0);
    if verified_at.is_none() || auth_version.is_none() {
        return (
            StatusCode::FORBIDDEN,
            [("X-Email-Verification-Required", "true")],
            Json(json!({"detail": "verify your email and choose a new password"})),
        )
            .into_response();
    }
    if state.is_admin_email(&email, auth.user.as_ref()).await {
        return api_err(StatusCode::FORBIDDEN, "this email is reserved; use Google")
            .into_response();
    }
    state.rate_limiter.clear_account(&email);
    let av = auth_version.unwrap();
    let name = account
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&email)
        .to_string();
    let user_json = json!({
        "email": email,
        "name": name,
        "picture": "",
        "provider": "password",
        "auth_version": av,
    });
    let remember = body.get("remember").and_then(|v| v.as_bool()) == Some(true);
    let prev = browser_session_hashes(&auth);
    let sid = match start_web_session(&state, &prev, &email, av, remember, false, "password", "").await {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    let mut new_sess = SessionData::default();
    new_sess.auth_session = Some(sid.clone());
    let mut resp = Json(json!({"ok": true, "user": user_json})).into_response();
    set_session_cookie_header(&mut resp, &state, &new_sess);
    set_remember_cookie_header(&mut resp, &state, &sid, remember);
    resp
}

pub async fn get_profile(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
) -> Response {
    let Some(ref u) = auth.user else {
        return api_err(StatusCode::UNAUTHORIZED, "login required").into_response();
    };
    let mut base = json!({
        "email": u.email,
        "name": u.name,
        "display_name": "",
        "default_language": "",
    });
    let Some(ref db) = state.db else {
        return Json(json!({"configured": false, "profile": base})).into_response();
    };
    let q = SelectQuery::new("*").eq("user_email", &u.email).limit(1);
    match db.select("profiles", q).await {
        Ok(res) => {
            if let Some(row) = res.data.first() {
                base["display_name"] = json!(row
                    .get("display_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""));
                base["default_language"] = json!(row
                    .get("default_language")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""));
            }
            Json(json!({"configured": true, "profile": base})).into_response()
        }
        Err(e) => db_err_response(e).into_response(),
    }
}

pub async fn update_profile(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Json(body): Json<Value>,
) -> Response {
    let Some(ref u) = auth.user else {
        return api_err(StatusCode::UNAUTHORIZED, "login required").into_response();
    };
    let Some(ref db) = state.db else {
        return api_err(StatusCode::NOT_FOUND, "profile not configured").into_response();
    };
    let display_name: String = body
        .get("display_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .chars()
        .take(50)
        .collect();
    let default_language = body
        .get("default_language")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !default_language.is_empty() && !matches!(default_language.as_str(), "python" | "c" | "cpp")
    {
        return api_err(StatusCode::BAD_REQUEST, "bad default_language").into_response();
    }
    let row = json!({
        "user_email": u.email,
        "display_name": display_name,
        "default_language": default_language,
    });
    if let Err(e) = db.upsert("profiles", row.clone(), "user_email").await {
        return db_err_response(e).into_response();
    }
    state.profile_name_cache.lock().unwrap().remove(&u.email);
    Json(json!({
        "ok": true,
        "profile": {
            "email": u.email,
            "user_email": u.email,
            "display_name": display_name,
            "default_language": default_language,
        }
    }))
    .into_response()
}

pub async fn export_profile(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
) -> Response {
    let Some(ref u) = auth.user else {
        return api_err(StatusCode::UNAUTHORIZED, "login required").into_response();
    };
    let Some(ref db) = state.db else {
        return api_err(StatusCode::SERVICE_UNAVAILABLE, "account export unavailable")
            .into_response();
    };
    let specs: &[(&str, &str, &str, &[&str])] = &[
        ("users", "email", "email", &["email", "name", "created_at"]),
        (
            "profiles",
            "user_email",
            "user_email",
            &["display_name", "default_language"],
        ),
        (
            "submissions",
            "user_email",
            "id",
            &[
                "id",
                "created_at",
                "problem",
                "language",
                "filename",
                "code",
                "verdict",
                "accepted",
                "passed",
                "total",
                "score",
                "kind",
                "contest_id",
                "tests_hash",
                "grader_version",
            ],
        ),
        (
            "judge_jobs",
            "user_email",
            "id",
            &[
                "id",
                "created_at",
                "started_at",
                "finished_at",
                "status",
                "kind",
                "problem",
                "language",
                "contest_id",
            ],
        ),
        (
            "contest_registrations",
            "user_email",
            "contest_id",
            &["contest_id", "registered_at"],
        ),
        (
            "reports",
            "user_email",
            "id",
            &["id", "created_at", "problem", "kind", "message", "status"],
        ),
    ];

    let mut export_map = Map::new();
    let mut total_bytes = 0usize;
    for &(table, owner_col, order_col, allowed) in specs {
        let mut cols: Vec<&str> = vec![owner_col];
        cols.extend_from_slice(allowed);
        let mut entries = Vec::new();
        let mut offset = 0usize;
        loop {
            if offset > 10_000 {
                return api_err(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "ข้อมูลมากเกินไป กรุณาติดต่อผู้ดูแลเพื่อส่งออก",
                )
                .into_response();
            }
            let q = SelectQuery::new(cols.join(","))
                .eq(owner_col, &u.email)
                .order(order_col, false)
                .range(offset, offset + 99);
            let Ok(res) = db.select(table, q).await else {
                return api_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "ส่งออกข้อมูลไม่สำเร็จ กรุณาลองใหม่ภายหลัง",
                )
                .into_response();
            };
            if res.data.is_empty() {
                break;
            }
            offset += res.data.len();
            for row in res.data {
                if row.get(owner_col).and_then(|v| v.as_str()) != Some(u.email.as_str()) {
                    return api_err(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "ส่งออกข้อมูลไม่สำเร็จ กรุณาลองใหม่ภายหลัง",
                    )
                    .into_response();
                }
                let mut entry = Map::new();
                for &k in allowed {
                    if let Some(v) = row.get(k) {
                        entry.insert(k.into(), v.clone());
                    }
                }
                let entry_val = Value::Object(entry);
                total_bytes += serde_json::to_vec(&entry_val).map(|b| b.len()).unwrap_or(0);
                if total_bytes > 20 * 1024 * 1024 {
                    return api_err(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "ข้อมูลมากเกินไป กรุณาติดต่อผู้ดูแลเพื่อส่งออก",
                    )
                    .into_response();
                }
                entries.push(entry_val);
            }
        }
        export_map.insert(table.into(), Value::Array(entries));
    }

    let payload = json!({
        "exported_at": chrono::Utc::now().to_rfc3339(),
        "format_version": 1,
        "data": Value::Object(export_map),
    });
    (
        StatusCode::OK,
        [
            (CACHE_CONTROL, HeaderValue::from_static("private, no-store")),
            (
                CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment; filename=\"newbiegrader-account.json\""),
            ),
        ],
        Json(payload),
    )
        .into_response()
}

pub async fn delete_profile(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
    Json(body): Json<Value>,
) -> Response {
    let Some(ref u) = auth.user else {
        return api_err(StatusCode::UNAUTHORIZED, "login required").into_response();
    };
    if state.queue_mode != "database" {
        return api_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "การลบบัญชีต้องใช้ระบบคิวฐานข้อมูล กรุณาติดต่อผู้ดูแล",
        )
        .into_response();
    }
    let Some(ref db) = state.db else {
        return api_err(StatusCode::SERVICE_UNAVAILABLE, "identity service unavailable")
            .into_response();
    };
    if body.get("confirmation").and_then(|v| v.as_str()) != Some(u.email.as_str()) {
        return api_err(StatusCode::BAD_REQUEST, "กรุณาพิมพ์อีเมลบัญชีเพื่อยืนยันการลบ")
            .into_response();
    }
    if state.is_admin_email(&u.email, Some(u)).await {
        return api_err(
            StatusCode::CONFLICT,
            "กรุณาให้ผู้ดูแลอีกคนถอนสิทธิ์ผู้ดูแลก่อนลบบัญชี",
        )
        .into_response();
    }
    let Ok(prepared) = db
        .rpc("account_delete_begin", json!({"p_email": u.email}))
        .await
    else {
        return api_err(StatusCode::SERVICE_UNAVAILABLE, "identity service unavailable")
            .into_response();
    };
    if prepared.get("busy").and_then(|v| v.as_bool()) == Some(true) {
        return api_err(
            StatusCode::CONFLICT,
            "ยังมีงานตรวจอยู่ กรุณารอให้งานจบก่อนลบบัญชี",
        )
        .into_response();
    }
    if prepared.get("pending").and_then(|v| v.as_bool()) != Some(true) {
        return api_err(StatusCode::SERVICE_UNAVAILABLE, "เตรียมลบบัญชีไม่สำเร็จ")
            .into_response();
    }

    let deleter = AccountDeletion::new(
        std::sync::Arc::clone(db),
        db.supabase_url().to_string(),
        state.supabase_auth_key.clone(),
    );
    let auth_subject = prepared.get("auth_subject").and_then(|v| v.as_str());
    if deleter.resume(&u.email, auth_subject).await.is_err() {
        return api_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "บัญชีถูกระงับการเข้าสู่ระบบแล้ว แต่การลบยังไม่ครบ กรุณาติดต่อผู้ดูแล",
        )
        .into_response();
    }

    state.profile_name_cache.lock().unwrap().remove(&u.email);
    state.bust_stats_cache();
    let mut resp = (
        StatusCode::OK,
        [(CACHE_CONTROL, HeaderValue::from_static("private, no-store"))],
        Json(json!({"ok": true})),
    )
        .into_response();
    set_session_cookie_header(&mut resp, &state, &SessionData::default());
    set_remember_cookie_header(&mut resp, &state, "", false);
    resp
}

pub async fn admin_account_audit(
    State(state): State<AppState>,
    Extension(auth): Extension<RequestAuth>,
) -> Response {
    let email = auth.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
    if !state.is_admin_email(email, auth.user.as_ref()).await {
        return api_err(StatusCode::FORBIDDEN, "admin only").into_response();
    }
    let Some(ref db) = state.db else {
        return api_err(StatusCode::SERVICE_UNAVAILABLE, "audit unavailable").into_response();
    };
    let q = SelectQuery::new("id,created_at,event,counts")
        .order("created_at", true)
        .limit(100);
    let Ok(res) = db.select("account_audit", q).await else {
        return api_err(StatusCode::SERVICE_UNAVAILABLE, "audit unavailable").into_response();
    };
    let count_fields: HashSet<&str> = [
        "submissions",
        "profiles",
        "judge_jobs",
        "judge_quota_events",
        "contest_registrations",
        "reports",
        "web_sessions",
    ]
    .into_iter()
    .collect();
    let mut events = Vec::new();
    for row in res.data {
        if row.get("event").and_then(|v| v.as_str()) != Some("account_deleted") {
            continue;
        }
        let Some(counts) = row.get("counts").and_then(|v| v.as_object()) else {
            continue;
        };
        let mut clean_counts = Map::new();
        for (k, v) in counts {
            if count_fields.contains(k.as_str()) {
                if let Some(n) = v.as_i64().filter(|&n| n >= 0) {
                    clean_counts.insert(k.clone(), json!(n));
                }
            }
        }
        events.push(json!({
            "id": row.get("id"),
            "created_at": row.get("created_at"),
            "event": "account_deleted",
            "counts": clean_counts,
        }));
    }
    Json(json!({"events": events})).into_response()
}
