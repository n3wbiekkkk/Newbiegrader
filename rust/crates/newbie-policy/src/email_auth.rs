use regex::Regex;
use reqwest::redirect::Policy;
use reqwest::Client;
use serde_json::{json, Value};
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use thiserror::Error;
use uuid::Uuid;

static EMAIL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[^@\s]+@[^@\s]+\.[^@\s]+$").expect("valid email regex"));

#[derive(Debug, Error)]
pub enum EmailAuthError {
    #[error("auth provider unavailable")]
    Unavailable,
    #[error("provider rate limited")]
    RateLimited { retry_after: u64 },
    #[error("invalid verification code")]
    InvalidCode,
    #[error("bad email")]
    BadEmail,
}

pub fn normalize_email(value: &str) -> Result<String, EmailAuthError> {
    let email = value.trim().to_ascii_lowercase();
    if email.len() > 254 || !email.is_ascii() || !EMAIL_RE.is_match(&email) {
        return Err(EmailAuthError::BadEmail);
    }
    Ok(email)
}

fn validate_supabase_auth_url(url: &str, key: &str) -> Result<String, EmailAuthError> {
    if key.is_empty() {
        return Err(EmailAuthError::Unavailable);
    }
    let parsed = url::Url::parse(url).map_err(|_| EmailAuthError::Unavailable)?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !matches!(parsed.path(), "" | "/")
    {
        return Err(EmailAuthError::Unavailable);
    }
    Ok(url.trim_end_matches('/').to_string())
}

fn no_redirect_client(timeout_s: u64) -> Result<Client, EmailAuthError> {
    Client::builder()
        .redirect(Policy::none())
        .use_rustls_tls()
        .timeout(Duration::from_secs(timeout_s))
        .build()
        .map_err(|_| EmailAuthError::Unavailable)
}

async fn post_auth(
    url: &str,
    key: &str,
    path: &str,
    body: Value,
    verify: bool,
) -> Result<Value, EmailAuthError> {
    let base = validate_supabase_auth_url(url, key)?;
    let client = no_redirect_client(15)?;
    let resp = client
        .post(format!("{}/auth/v1/{}", base, path))
        .header("apikey", key)
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|_| EmailAuthError::Unavailable)?;

    let status = resp.status().as_u16();
    let retry_hdr = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(60)
        .clamp(1, 3600);
    let bytes = resp.bytes().await.map_err(|_| EmailAuthError::Unavailable)?;
    if status == 429 {
        return Err(EmailAuthError::RateLimited {
            retry_after: retry_hdr,
        });
    }
    if verify && matches!(status, 400 | 401 | 403 | 422) {
        return Err(EmailAuthError::InvalidCode);
    }
    if !(200..300).contains(&status) || bytes.len() > 131_072 {
        return Err(EmailAuthError::Unavailable);
    }
    let parsed: Value =
        serde_json::from_slice(&bytes).map_err(|_| EmailAuthError::Unavailable)?;
    if !parsed.is_object() {
        return Err(EmailAuthError::Unavailable);
    }
    Ok(parsed)
}

pub async fn request_code(url: &str, key: &str, email: &str) -> Result<(), EmailAuthError> {
    post_auth(
        url,
        key,
        "otp",
        json!({"email": email, "create_user": true}),
        false,
    )
    .await?;
    Ok(())
}

pub async fn verify_code(
    url: &str,
    key: &str,
    email: &str,
    token: &str,
) -> Result<String, EmailAuthError> {
    let res = post_auth(
        url,
        key,
        "verify",
        json!({"email": email, "token": token, "type": "email"}),
        true,
    )
    .await?;
    let user = res.get("user").ok_or(EmailAuthError::InvalidCode)?;
    let id_str = user
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or(EmailAuthError::InvalidCode)?;
    let subject = Uuid::parse_str(id_str)
        .map_err(|_| EmailAuthError::InvalidCode)?
        .to_string();
    let user_email = user
        .get("email")
        .and_then(|v| v.as_str())
        .ok_or(EmailAuthError::InvalidCode)?;
    let norm = normalize_email(user_email).map_err(|_| EmailAuthError::InvalidCode)?;
    let confirmed = user
        .get("email_confirmed_at")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .is_some();
    if norm != email || !confirmed {
        return Err(EmailAuthError::InvalidCode);
    }
    Ok(subject)
}

pub async fn delete_identity(url: &str, key: &str, subject: &str) -> Result<(), EmailAuthError> {
    let parsed_uuid = Uuid::parse_str(subject).map_err(|_| EmailAuthError::Unavailable)?;
    let base = validate_supabase_auth_url(url, key)?;
    let client = no_redirect_client(15)?;
    let resp = client
        .delete(format!("{}/auth/v1/admin/users/{}", base, parsed_uuid))
        .header("apikey", key)
        .header("Authorization", format!("Bearer {}", key))
        .send()
        .await
        .map_err(|_| EmailAuthError::Unavailable)?;
    let status = resp.status().as_u16();
    if status == 404 || (200..300).contains(&status) {
        return Ok(());
    }
    Err(EmailAuthError::Unavailable)
}

pub async fn find_identity(
    url: &str,
    key: &str,
    email: &str,
) -> Result<Option<String>, EmailAuthError> {
    let base = validate_supabase_auth_url(url, key)?;
    let target = normalize_email(email)?;
    let deadline = Instant::now() + Duration::from_secs(20);
    for page in 1..=100 {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return Err(EmailAuthError::Unavailable);
        };
        let timeout_s = rem.as_secs().clamp(1, 5);
        let client = no_redirect_client(timeout_s)?;
        let resp = client
            .get(format!(
                "{}/auth/v1/admin/users?page={}&per_page=100",
                base, page
            ))
            .header("apikey", key)
            .header("Authorization", format!("Bearer {}", key))
            .send()
            .await
            .map_err(|_| EmailAuthError::Unavailable)?;
        if !resp.status().is_success() {
            return Err(EmailAuthError::Unavailable);
        }
        let bytes = resp.bytes().await.map_err(|_| EmailAuthError::Unavailable)?;
        if bytes.len() > 2 * 1024 * 1024 {
            return Err(EmailAuthError::Unavailable);
        }
        let parsed: Value =
            serde_json::from_slice(&bytes).map_err(|_| EmailAuthError::Unavailable)?;
        let users = parsed
            .get("users")
            .and_then(|v| v.as_array())
            .ok_or(EmailAuthError::Unavailable)?;
        for u in users {
            if u.get("email")
                .and_then(|v| v.as_str())
                .map(|s| s.to_ascii_lowercase())
                .as_deref()
                == Some(target.as_str())
            {
                let id_str = u
                    .get("id")
                    .and_then(|v| v.as_str())
                    .ok_or(EmailAuthError::Unavailable)?;
                let uuid = Uuid::parse_str(id_str).map_err(|_| EmailAuthError::Unavailable)?;
                return Ok(Some(uuid.to_string()));
            }
        }
        if users.len() < 100 {
            return Ok(None);
        }
    }
    Err(EmailAuthError::Unavailable)
}
