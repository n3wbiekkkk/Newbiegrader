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

/// The API may use a separate, TLS-only loopback Auth gateway. The root
/// cert is trusted for only this client and never modifies machine-wide trust.
fn auth_target(
    default_url: &str,
    key: &str,
    override_url: Option<&str>,
    private_ca_file: Option<&str>,
) -> Result<(String, bool), EmailAuthError> {
    match (override_url, private_ca_file) {
        (None, None) => Ok((validate_supabase_auth_url(default_url, key)?, false)),
        (Some(url), Some(path)) if !path.is_empty() => {
            let base = validate_supabase_auth_url(url, key)?;
            let parsed = url::Url::parse(&base).map_err(|_| EmailAuthError::Unavailable)?;
            if parsed.host_str() != Some("127.0.0.1") || parsed.port().is_none() {
                return Err(EmailAuthError::Unavailable);
            }
            Ok((base, true))
        }
        _ => Err(EmailAuthError::Unavailable),
    }
}

fn auth_http_client(
    default_url: &str,
    key: &str,
    timeout_s: u64,
) -> Result<(String, Client), EmailAuthError> {
    let configured = std::env::var("NEWBIEGRADER_AUTH_TLS_URL").ok();
    let private_ca = std::env::var("NEWBIEGRADER_AUTH_CA_FILE").ok();
    let (base, loopback) = auth_target(
        default_url,
        key,
        configured.as_deref(),
        private_ca.as_deref(),
    )?;
    let mut builder = Client::builder()
        .redirect(Policy::none())
        .use_rustls_tls()
        .timeout(Duration::from_secs(timeout_s));
    if loopback {
        let mut pem = Vec::new();
        let path = private_ca.ok_or(EmailAuthError::Unavailable)?;
        let mut file = std::fs::File::open(path).map_err(|_| EmailAuthError::Unavailable)?;
        if !file
            .metadata()
            .map_err(|_| EmailAuthError::Unavailable)?
            .is_file()
        {
            return Err(EmailAuthError::Unavailable);
        }
        std::io::Read::read_to_end(&mut std::io::Read::take(&mut file, 16_385), &mut pem)
            .map_err(|_| EmailAuthError::Unavailable)?;
        if pem.len() > 16_384 {
            return Err(EmailAuthError::Unavailable);
        }
        let ca = reqwest::Certificate::from_pem(&pem).map_err(|_| EmailAuthError::Unavailable)?;
        builder = builder
            .no_proxy()
            .tls_built_in_root_certs(false)
            .add_root_certificate(ca);
    }
    Ok((
        base,
        builder.build().map_err(|_| EmailAuthError::Unavailable)?,
    ))
}

async fn post_auth(
    url: &str,
    key: &str,
    path: &str,
    body: Value,
    verify: bool,
) -> Result<Value, EmailAuthError> {
    let (base, client) = auth_http_client(url, key, 15)?;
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
    let bytes = resp
        .bytes()
        .await
        .map_err(|_| EmailAuthError::Unavailable)?;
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
    let parsed: Value = serde_json::from_slice(&bytes).map_err(|_| EmailAuthError::Unavailable)?;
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
    let (base, client) = auth_http_client(url, key, 15)?;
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
    let target = normalize_email(email)?;
    let deadline = Instant::now() + Duration::from_secs(20);
    for page in 1..=100 {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return Err(EmailAuthError::Unavailable);
        };
        let timeout_s = rem.as_secs().clamp(1, 5);
        let (base, client) = auth_http_client(url, key, timeout_s)?;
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
        let bytes = resp
            .bytes()
            .await
            .map_err(|_| EmailAuthError::Unavailable)?;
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

#[cfg(test)]
mod transport_tests {
    use super::auth_target;

    #[test]
    fn requires_https_and_preserves_valid_managed_default() {
        assert_eq!(
            auth_target("https://example.invalid/", "secret", None, None).unwrap(),
            ("https://example.invalid".into(), false)
        );
        assert!(auth_target("http://example.invalid", "secret", None, None).is_err());
    }

    #[test]
    fn local_override_is_fail_closed_and_requires_a_ca_and_an_explicit_tls_port() {
        for url in [
            "http://127.0.0.1:18255",
            "https://example.invalid:18255",
            "https://127.0.0.1",
            "https://127.0.0.1:18255/path",
            "https://127.0.0.1:18255/?redirect=x",
            "https://name@127.0.0.1:18255",
        ] {
            assert!(auth_target(
                "https://example.invalid",
                "secret",
                Some(url),
                Some("/local-ca")
            )
            .is_err());
        }
        let local = "https://127.0.0.1:18255";
        assert!(auth_target("https://example.invalid", "secret", Some(local), None).is_err());
        assert!(auth_target("https://example.invalid", "secret", None, Some("/local-ca")).is_err());
        assert!(auth_target("http://127.0.0.1:18251", "", Some(local), Some("/local-ca")).is_err());
        assert_eq!(
            auth_target(
                "http://127.0.0.1:18251",
                "secret",
                Some(local),
                Some("/local-ca")
            )
            .unwrap(),
            (local.into(), true)
        );
    }
}
