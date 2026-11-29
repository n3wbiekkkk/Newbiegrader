use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::header::{CACHE_CONTROL, COOKIE, ORIGIN, REFERER, SET_COOKIE, VARY};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use cookie::{Cookie, SameSite};
use hmac::{Hmac, Mac};
use ipnet::IpNet;
use pbkdf2::pbkdf2_hmac;
use rand::RngCore;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{LazyLock, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::state::AppState;

type HmacSha256 = Hmac<Sha256>;

pub const SESSION_COOKIE_NAME: &str = "ng_session";
pub const REMEMBER_COOKIE_NAME: &str = "ng_remember";
pub const OAUTH_BINDING_COOKIE: &str = "ng_oauth_bind";
pub const REMEMBER_MAX_AGE_SECS: i64 = 365 * 24 * 3600;
pub const SESSION_MAX_AGE_SECS: i64 = 30 * 24 * 3600;
pub const PBKDF2_ITERS: u32 = 210_000;

static TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{43}$").expect("valid token regex"));

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_next: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_remember: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_browser_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email_challenge: Option<EmailChallenge>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmailChallenge {
    pub email: String,
    pub issued_at: i64,
}

impl SessionData {
    pub fn is_empty(&self) -> bool {
        self.auth_session.is_none()
            && self.oauth_state.is_none()
            && self.oauth_next.is_none()
            && self.oauth_remember.is_none()
            && self.oauth_browser_hash.is_none()
            && self.email_challenge.is_none()
    }
}

#[derive(Debug, Clone)]
pub struct VerifiedUser {
    pub email: String,
    pub name: String,
    pub picture: String,
    pub provider: String,
    pub auth_version: i64,
    pub db_admin: bool,
}

#[derive(Debug, Clone)]
pub struct RequestAuth {
    pub user: Option<VerifiedUser>,
    pub session: SessionData,
    pub remember_token: String,
    pub session_dirty: bool,
}

pub fn generate_token_32() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn generate_token_16() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn session_hash(token: &str) -> String {
    if !TOKEN_RE.is_match(token) {
        return String::new();
    }
    hex::encode(Sha256::digest(token.as_bytes()))
}

pub fn sign_payload(secret: &[u8], salt: &str, payload: &Value) -> String {
    let raw = serde_json::to_vec(payload).unwrap_or_default();
    let b64 = URL_SAFE_NO_PAD.encode(raw);
    let ts = unix_now();
    let msg = format!("{}.{}.{}", salt, ts, b64);
    let mut mac = HmacSha256::new_from_slice(secret).expect("hmac key");
    mac.update(msg.as_bytes());
    let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    format!("{}.{}.{}", ts, b64, sig)
}

pub fn verify_payload(secret: &[u8], salt: &str, token: &str, max_age_s: i64) -> Option<Value> {
    let mut parts = token.splitn(3, '.');
    let ts_str = parts.next()?;
    let b64 = parts.next()?;
    let sig_str = parts.next()?;
    let ts: i64 = ts_str.parse().ok()?;
    let now = unix_now();
    if now - ts > max_age_s || ts - now > 300 {
        return None;
    }
    let msg = format!("{}.{}.{}", salt, ts_str, b64);
    let mut mac = HmacSha256::new_from_slice(secret).ok()?;
    mac.update(msg.as_bytes());
    let expected_sig = URL_SAFE_NO_PAD.decode(sig_str).ok()?;
    mac.verify_slice(&expected_sig).ok()?;
    let raw = URL_SAFE_NO_PAD.decode(b64).ok()?;
    serde_json::from_slice(&raw).ok()
}

pub fn encode_session_cookie(secret: &[u8], data: &SessionData) -> String {
    let val = serde_json::to_value(data).unwrap_or_else(|_| json!({}));
    sign_payload(secret, "ng-session-v1", &val)
}

pub fn decode_session_cookie(secret: &[u8], raw: &str) -> SessionData {
    let Some(val) = verify_payload(secret, "ng-session-v1", raw, SESSION_MAX_AGE_SECS) else {
        return SessionData::default();
    };
    serde_json::from_value(val).unwrap_or_default()
}

pub fn extract_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        if let Some((k, v)) = part.trim().split_once('=') {
            if k.trim() == name {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

pub fn has_cookie_name(headers: &HeaderMap, name: &str) -> bool {
    let Some(raw) = headers.get(COOKIE).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    raw.split(';')
        .any(|part| part.split('=').next().map(str::trim) == Some(name))
}

pub fn build_set_cookie(
    name: &str,
    value: String,
    max_age_secs: i64,
    path: &str,
    secure: bool,
    samesite: SameSite,
) -> HeaderValue {
    let c = Cookie::build((name.to_string(), value))
        .path(path.to_string())
        .max_age(cookie::time::Duration::seconds(max_age_secs))
        .http_only(true)
        .secure(secure)
        .same_site(samesite)
        .build();
    HeaderValue::from_str(&c.to_string()).unwrap_or_else(|_| HeaderValue::from_static(""))
}

pub fn build_delete_cookie(name: &str, path: &str, secure: bool, samesite: SameSite) -> HeaderValue {
    let c = Cookie::build((name.to_string(), ""))
        .path(path.to_string())
        .max_age(cookie::time::Duration::seconds(0))
        .http_only(true)
        .secure(secure)
        .same_site(samesite)
        .build();
    HeaderValue::from_str(&c.to_string()).unwrap_or_else(|_| HeaderValue::from_static(""))
}

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------- Password hashing (compatible with Python pbkdf2$210000$...) ----------

pub fn hash_password(pw: &str) -> String {
    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    let mut dk = [0u8; 32];
    pbkdf2_hmac::<Sha256>(pw.as_bytes(), &salt, PBKDF2_ITERS, &mut dk);
    format!(
        "pbkdf2${}${}${}",
        PBKDF2_ITERS,
        hex::encode(salt),
        hex::encode(dk)
    )
}

pub fn verify_password(pw: &str, stored: &str) -> bool {
    let parts: Vec<&str> = stored.split('$').collect();
    if parts.len() != 4 {
        return false;
    }
    let Ok(iters) = parts[1].parse::<u32>() else {
        return false;
    };
    if !(1000..=1_000_000).contains(&iters) || parts[2].len() > 128 || parts[3].len() > 256 {
        return false;
    }
    let (Ok(salt), Ok(expected)) = (hex::decode(parts[2]), hex::decode(parts[3])) else {
        return false;
    };
    let mut dk = vec![0u8; expected.len()];
    pbkdf2_hmac::<Sha256>(pw.as_bytes(), &salt, iters, &mut dk);
    constant_time_eq(&dk, &expected)
}

pub fn dummy_verify(pw: &str) {
    let mut dk = [0u8; 32];
    pbkdf2_hmac::<Sha256>(pw.as_bytes(), &[0u8; 16], PBKDF2_ITERS, &mut dk);
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ---------- CSRF + Client IP + Rate Limits ----------

pub fn origin_tuple(value: &str) -> Option<(String, String, u16)> {
    let parsed = url::Url::parse(value.trim()).ok()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let port = parsed
        .port_or_known_default()
        .unwrap_or(if scheme == "https" { 443 } else { 80 });
    Some((scheme, host, port))
}

fn is_loopback_origin(origin: &(String, String, u16)) -> bool {
    if origin.0 != "http" {
        return false;
    }
    if origin.1 == "localhost" {
        return true;
    }
    origin
        .1
        .parse::<IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

pub fn origin_allowed(state: &AppState, raw: &str) -> bool {
    let Some(tup) = origin_tuple(raw) else {
        return false;
    };
    if state.trusted_origins.contains(&tup) {
        return true;
    }
    if state.dev_mode && is_loopback_origin(&tup) {
        return true;
    }
    false
}

pub fn client_ip(state: &AppState, headers: &HeaderMap, peer_addr: Option<SocketAddr>) -> String {
    let peer = peer_addr
        .map(|s| s.ip().to_string())
        .unwrap_or_else(|| "unknown".into());
    let Ok(peer_ip) = peer.parse::<IpAddr>() else {
        return peer.chars().take(64).collect();
    };
    if !state.trusted_proxy_nets.iter().any(|n: &IpNet| n.contains(&peer_ip)) {
        return peer.chars().take(64).collect();
    }
    let xff_raw = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let xff: Vec<&str> = xff_raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if !xff.is_empty() {
        let slice = if xff.len() > 32 {
            &xff[xff.len() - 32..]
        } else {
            &xff[..]
        };
        let mut chosen = peer.clone();
        for &entry in slice.iter().rev() {
            let Ok(addr) = entry.parse::<IpAddr>() else {
                break;
            };
            if state.trusted_proxy_nets.iter().any(|n| n.contains(&addr)) {
                continue;
            }
            chosen = entry.to_string();
            break;
        }
        return chosen.chars().take(64).collect();
    }
    peer.chars().take(64).collect()
}

#[derive(Default)]
pub struct RateLimiter {
    ip_hits: Mutex<HashMap<String, Vec<Instant>>>,
    account_hits: Mutex<HashMap<String, Vec<Instant>>>,
}

impl RateLimiter {
    pub fn check_login(&self, ip: &str, email: &str) -> Result<(), (u64, &'static str)> {
        let now = Instant::now();
        {
            let mut map = self.ip_hits.lock().unwrap();
            let hits = map.entry(ip.to_string()).or_default();
            hits.retain(|&t| now.duration_since(t).as_secs() < 300);
            if hits.len() >= 200 {
                return Err((60, "too many attempts from this network, try later"));
            }
            hits.push(now);
            if map.len() > 10_000 {
                map.retain(|_, v| {
                    v.last()
                        .map(|t| now.duration_since(*t).as_secs() < 300)
                        .unwrap_or(false)
                });
            }
        }
        let norm = email.trim().to_ascii_lowercase();
        if !norm.is_empty() {
            let mut map = self.account_hits.lock().unwrap();
            let hits = map.entry(norm).or_default();
            hits.retain(|&t| now.duration_since(t).as_secs() < 900);
            if hits.len() >= 8 {
                let retry = hits
                    .first()
                    .map(|t| 900u64.saturating_sub(now.duration_since(*t).as_secs()) + 1)
                    .unwrap_or(60);
                return Err((
                    retry,
                    "too many attempts for this account, please wait a few minutes",
                ));
            }
            hits.push(now);
        }
        Ok(())
    }

    pub fn clear_account(&self, email: &str) {
        self.account_hits
            .lock()
            .unwrap()
            .remove(&email.trim().to_ascii_lowercase());
    }
}

// ---------- Axum Middlewares ----------

pub async fn security_headers_mw(req: Request<Body>, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("SAMEORIGIN"),
    );
    h.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    h.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static(
            "default-src 'self'; base-uri 'none'; object-src 'none'; script-src 'self'; \
             style-src 'self' 'unsafe-inline' https://fonts.googleapis.com; \
             font-src https://fonts.gstatic.com; img-src 'self' data: https:; \
             frame-src 'self'; frame-ancestors 'self'; \
             form-action 'self' https://accounts.google.com",
        ),
    );
    if path.starts_with("/api/auth/") {
        h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        h.insert(
            HeaderName::from_static("pragma"),
            HeaderValue::from_static("no-cache"),
        );
    }
    if path == "/api/history"
        || path.starts_with("/api/history/")
        || path == "/api/admin"
        || path.starts_with("/api/admin/")
    {
        h.insert(
            CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
        h.insert(VARY, HeaderValue::from_static("Cookie"));
    }
    resp
}

pub async fn csrf_origin_mw(
    State(state): State<AppState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let method = req.method().clone();
    if matches!(
        method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) {
        let headers = req.headers();
        let allowed = if let Some(origin) = headers.get(ORIGIN).and_then(|v| v.to_str().ok()) {
            origin_allowed(&state, origin)
        } else if let Some(referer) = headers.get(REFERER).and_then(|v| v.to_str().ok()) {
            origin_allowed(&state, referer)
        } else {
            !has_cookie_name(headers, SESSION_COOKIE_NAME)
        };
        if !allowed {
            eprintln!("[web] csrf refused {} {}", method, req.uri().path());
            return (
                StatusCode::FORBIDDEN,
                Json(json!({"detail": "cross-origin request refused"})),
            )
                .into_response();
        }
    }
    next.run(req).await
}

pub async fn verified_identity_mw(
    State(state): State<AppState>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let raw_sess = extract_cookie(req.headers(), SESSION_COOKIE_NAME);
    let mut session = raw_sess
        .as_deref()
        .map(|v| decode_session_cookie(&state.session_secret, v))
        .unwrap_or_default();
    let raw_rem = extract_cookie(req.headers(), REMEMBER_COOKIE_NAME).unwrap_or_default();
    let remember_token = verify_payload(
        &state.session_secret,
        "remember-me-v3",
        &raw_rem,
        REMEMBER_MAX_AGE_SECS,
    )
    .and_then(|v| v.get("sid").and_then(|s| s.as_str()).map(String::from))
    .filter(|t| !session_hash(t).is_empty())
    .unwrap_or_default();

    let mut verified_user: Option<VerifiedUser> = None;
    let mut dirty = false;

    if path != "/api/auth/logout" {
        if let Some(ref token) = session.auth_session {
            if !session_hash(token).is_empty() {
                match state.verify_session_rpc(token, "session", &[]).await {
                    Ok(Some(u)) => verified_user = Some(u),
                    Ok(None) => {
                        session.auth_session = None;
                        dirty = true;
                    }
                    Err(_) => {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            [(CACHE_CONTROL, HeaderValue::from_static("no-store"))],
                            Json(json!({"detail": "identity service unavailable"})),
                        )
                            .into_response();
                    }
                }
            }
        }
    }

    let public_api = matches!(
        path.as_str(),
        "/api/home" | "/api/health" | "/api/version" | "/api/languages"
    ) || path.starts_with("/api/auth/");
    let protected = path.starts_with("/api/") && !public_api;

    if protected && method != Method::OPTIONS && verified_user.is_none() {
        return (
            StatusCode::UNAUTHORIZED,
            [(CACHE_CONTROL, HeaderValue::from_static("private, no-store"))],
            Json(json!({"detail": "login required"})),
        )
            .into_response();
    }

    req.extensions_mut().insert(RequestAuth {
        user: verified_user,
        session: session.clone(),
        remember_token,
        session_dirty: dirty,
    });

    // Capture ConnectInfo if present; ignore if not.
    let _ = req.extensions().get::<ConnectInfo<SocketAddr>>();

    let mut resp = next.run(req).await;
    if protected {
        resp.headers_mut().insert(
            CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
    }
    if dirty && !resp.headers().contains_key(SET_COOKIE) {
        let cookie_val = if session.is_empty() {
            build_delete_cookie(
                SESSION_COOKIE_NAME,
                "/",
                state.cookie_secure,
                state.cookie_samesite,
            )
        } else {
            let encoded = encode_session_cookie(&state.session_secret, &session);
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
    resp
}

pub fn browser_session_hashes(auth: &RequestAuth) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(ref s) = auth.session.auth_session {
        let h = session_hash(s);
        if !h.is_empty() {
            out.push(h);
        }
    }
    let rh = session_hash(&auth.remember_token);
    if !rh.is_empty() && !out.contains(&rh) {
        out.push(rh);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_password_roundtrip() {
        let h = hash_password("SecretPass123!");
        assert!(h.starts_with("pbkdf2$210000$"));
        assert!(verify_password("SecretPass123!", &h));
        assert!(!verify_password("WrongPass!", &h));
    }

    #[test]
    fn test_session_cookie_hmac_roundtrip() {
        let secret = b"0123456789abcdef0123456789abcdef";
        let mut s = SessionData::default();
        let tok = generate_token_32();
        assert_eq!(tok.len(), 43);
        s.auth_session = Some(tok.clone());
        let enc = encode_session_cookie(secret, &s);
        let dec = decode_session_cookie(secret, &enc);
        assert_eq!(dec.auth_session.as_deref(), Some(tok.as_str()));
        assert!(!session_hash(&tok).is_empty());
    }
}
