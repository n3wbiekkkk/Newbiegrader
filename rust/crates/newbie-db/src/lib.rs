use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use reqwest::Client;
use serde_json::Value;
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseRole {
    Api,
    Worker,
}

#[derive(Debug, Error)]
pub enum DbError {
    #[error("database HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("database transport error: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("database error: {0}")]
    Other(#[from] anyhow::Error),
}

#[derive(Debug, Clone)]
pub enum Filter {
    Eq(String, String),
    Neq(String, String),
    In(String, Vec<String>),
    IsNull(String),
    NotNull(String),
    Gte(String, String),
    Gt(String, String),
    Lte(String, String),
    Lt(String, String),
}

impl Filter {
    fn as_query_pair(&self) -> (String, String) {
        match self {
            Filter::Eq(c, v) => (c.clone(), format!("eq.{}", v)),
            Filter::Neq(c, v) => (c.clone(), format!("neq.{}", v)),
            Filter::In(c, vs) => {
                let joined = vs
                    .iter()
                    .map(|s| {
                        if s.contains(',') || s.contains('"') {
                            format!("\"{}\"", s.replace('"', "\\\""))
                        } else {
                            s.clone()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                (c.clone(), format!("in.({})", joined))
            }
            Filter::IsNull(c) => (c.clone(), "is.null".into()),
            Filter::NotNull(c) => (c.clone(), "not.is.null".into()),
            Filter::Gte(c, v) => (c.clone(), format!("gte.{}", v)),
            Filter::Gt(c, v) => (c.clone(), format!("gt.{}", v)),
            Filter::Lte(c, v) => (c.clone(), format!("lte.{}", v)),
            Filter::Lt(c, v) => (c.clone(), format!("lt.{}", v)),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SelectQuery {
    pub columns: String,
    pub filters: Vec<Filter>,
    pub orders: Vec<(String, bool)>,
    pub limit: Option<usize>,
    pub range: Option<(usize, usize)>,
    pub count_exact: bool,
}

impl SelectQuery {
    pub fn new(columns: impl Into<String>) -> Self {
        Self {
            columns: columns.into(),
            ..Default::default()
        }
    }

    pub fn eq(mut self, col: impl Into<String>, val: impl Into<String>) -> Self {
        self.filters.push(Filter::Eq(col.into(), val.into()));
        self
    }

    pub fn in_list(mut self, col: impl Into<String>, vals: Vec<String>) -> Self {
        self.filters.push(Filter::In(col.into(), vals));
        self
    }

    pub fn order(mut self, col: impl Into<String>, desc: bool) -> Self {
        self.orders.push((col.into(), desc));
        self
    }

    pub fn limit(mut self, n: usize) -> Self {
        self.limit = Some(n);
        self
    }

    pub fn range(mut self, start: usize, end: usize) -> Self {
        self.range = Some((start, end));
        self
    }

    pub fn count_exact(mut self) -> Self {
        self.count_exact = true;
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct SelectResult {
    pub data: Vec<Value>,
    pub count: Option<u64>,
}

#[async_trait]
pub trait DatabaseClient: Send + Sync {
    fn supabase_url(&self) -> &str;
    fn supabase_key(&self) -> &str;

    async fn rpc(&self, name: &str, params: Value) -> Result<Value>;
    async fn select(&self, table: &str, query: SelectQuery) -> Result<SelectResult>;
    async fn insert(&self, table: &str, row: Value, returning: bool) -> Result<Vec<Value>>;
    async fn upsert(&self, table: &str, row: Value, on_conflict: &str) -> Result<Vec<Value>>;
    async fn update(&self, table: &str, patch: Value, filters: Vec<Filter>) -> Result<Vec<Value>>;
    async fn delete(&self, table: &str, filters: Vec<Filter>) -> Result<Vec<Value>>;
    async fn storage_download(&self, bucket: &str, path: &str) -> Result<Vec<u8>>;
}

#[derive(Clone)]
pub struct SupabaseClient {
    url: String,
    key: String,
    http: Client,
    storage_http: Client,
}

impl SupabaseClient {
    pub fn new(url: &str, key: &str, role: DatabaseRole) -> Result<Self> {
        let base = url.trim().trim_end_matches('/').to_string();
        if base.is_empty() || key.trim().is_empty() {
            bail!("SUPABASE_URL and SUPABASE_KEY are required");
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            "apikey",
            HeaderValue::from_str(key).context("invalid SUPABASE_KEY")?,
        );
        let bearer = format!("Bearer {}", key);
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&bearer).context("invalid SUPABASE_KEY bearer")?,
        );
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        let mut builder = Client::builder()
            .default_headers(headers)
            .use_rustls_tls()
            .timeout(Duration::from_secs(match role {
                DatabaseRole::Worker => 120,
                DatabaseRole::Api => 30,
            }));
        if role == DatabaseRole::Worker {
            // Worker polling avoids HTTP/2 GOAWAY at connection turnover.
            builder = builder.http1_only();
        }
        let http = builder.build()?;

        let storage_http = Client::builder()
            .use_rustls_tls()
            .timeout(Duration::from_secs(30))
            .build()?;

        Ok(Self {
            url: base,
            key: key.to_string(),
            http,
            storage_http,
        })
    }

    pub fn from_env(role: DatabaseRole) -> Result<Option<Self>> {
        let url = std::env::var("SUPABASE_URL").unwrap_or_default();
        let key = std::env::var("SUPABASE_KEY").unwrap_or_default();
        if url.trim().is_empty() || key.trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(Self::new(&url, &key, role)?))
    }
}

fn parse_content_range_count(headers: &HeaderMap) -> Option<u64> {
    let raw = headers.get("content-range")?.to_str().ok()?;
    let (_, total) = raw.split_once('/')?;
    if total == "*" {
        return None;
    }
    total.parse::<u64>().ok()
}

fn decode_rows(bytes: &[u8]) -> Result<Vec<Value>> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let v: Value = serde_json::from_slice(bytes)?;
    match v {
        Value::Array(arr) => Ok(arr),
        Value::Object(_) => Ok(vec![v]),
        Value::Null => Ok(Vec::new()),
        _ => bail!("unexpected JSON shape from PostgREST"),
    }
}

#[async_trait]
impl DatabaseClient for SupabaseClient {
    fn supabase_url(&self) -> &str {
        &self.url
    }

    fn supabase_key(&self) -> &str {
        &self.key
    }

    async fn rpc(&self, name: &str, params: Value) -> Result<Value> {
        let endpoint = format!("{}/rest/v1/rpc/{}", self.url, name);
        let resp = self.http.post(&endpoint).json(&params).send().await?;
        let status = resp.status();
        let body = resp.bytes().await?;
        if !status.is_success() {
            return Err(DbError::Http {
                status: status.as_u16(),
                body: String::from_utf8_lossy(&body).chars().take(500).collect(),
            }
            .into());
        }
        if body.is_empty() {
            return Ok(Value::Null);
        }
        Ok(serde_json::from_slice(&body)?)
    }

    async fn select(&self, table: &str, query: SelectQuery) -> Result<SelectResult> {
        let mut endpoint = url::Url::parse(&format!("{}/rest/v1/{}", self.url, table))?;
        {
            let mut pairs = endpoint.query_pairs_mut();
            let cols = if query.columns.is_empty() {
                "*"
            } else {
                &query.columns
            };
            pairs.append_pair("select", cols);
            for f in &query.filters {
                let (k, v) = f.as_query_pair();
                pairs.append_pair(&k, &v);
            }
            if !query.orders.is_empty() {
                let ord = query
                    .orders
                    .iter()
                    .map(|(c, desc)| format!("{}.{}", c, if *desc { "desc" } else { "asc" }))
                    .collect::<Vec<_>>()
                    .join(",");
                pairs.append_pair("order", &ord);
            }
            if let Some(lim) = query.limit {
                pairs.append_pair("limit", &lim.to_string());
            }
        }
        let mut req = self.http.get(endpoint);
        if let Some((start, end)) = query.range {
            req = req.header("Range", format!("{}-{}", start, end));
        }
        if query.count_exact {
            req = req.header("Prefer", "count=exact");
        }
        let resp = req.send().await?;
        let status = resp.status();
        let count = parse_content_range_count(resp.headers());
        let body = resp.bytes().await?;
        if !status.is_success() {
            return Err(DbError::Http {
                status: status.as_u16(),
                body: String::from_utf8_lossy(&body).chars().take(500).collect(),
            }
            .into());
        }
        Ok(SelectResult {
            data: decode_rows(&body)?,
            count,
        })
    }

    async fn insert(&self, table: &str, row: Value, returning: bool) -> Result<Vec<Value>> {
        let endpoint = format!("{}/rest/v1/{}", self.url, table);
        let prefer = if returning {
            "return=representation"
        } else {
            "return=minimal"
        };
        let resp = self
            .http
            .post(&endpoint)
            .header("Prefer", prefer)
            .json(&row)
            .send()
            .await?;
        let status = resp.status();
        let body = resp.bytes().await?;
        if !status.is_success() {
            return Err(DbError::Http {
                status: status.as_u16(),
                body: String::from_utf8_lossy(&body).chars().take(500).collect(),
            }
            .into());
        }
        decode_rows(&body)
    }

    async fn upsert(&self, table: &str, row: Value, on_conflict: &str) -> Result<Vec<Value>> {
        let mut endpoint = url::Url::parse(&format!("{}/rest/v1/{}", self.url, table))?;
        if !on_conflict.is_empty() {
            endpoint
                .query_pairs_mut()
                .append_pair("on_conflict", on_conflict);
        }
        let resp = self
            .http
            .post(endpoint)
            .header("Prefer", "resolution=merge-duplicates,return=representation")
            .json(&row)
            .send()
            .await?;
        let status = resp.status();
        let body = resp.bytes().await?;
        if !status.is_success() {
            return Err(DbError::Http {
                status: status.as_u16(),
                body: String::from_utf8_lossy(&body).chars().take(500).collect(),
            }
            .into());
        }
        decode_rows(&body)
    }

    async fn update(&self, table: &str, patch: Value, filters: Vec<Filter>) -> Result<Vec<Value>> {
        let mut endpoint = url::Url::parse(&format!("{}/rest/v1/{}", self.url, table))?;
        {
            let mut pairs = endpoint.query_pairs_mut();
            for f in &filters {
                let (k, v) = f.as_query_pair();
                pairs.append_pair(&k, &v);
            }
        }
        let resp = self
            .http
            .patch(endpoint)
            .header("Prefer", "return=representation")
            .json(&patch)
            .send()
            .await?;
        let status = resp.status();
        let body = resp.bytes().await?;
        if !status.is_success() {
            return Err(DbError::Http {
                status: status.as_u16(),
                body: String::from_utf8_lossy(&body).chars().take(500).collect(),
            }
            .into());
        }
        decode_rows(&body)
    }

    async fn delete(&self, table: &str, filters: Vec<Filter>) -> Result<Vec<Value>> {
        let mut endpoint = url::Url::parse(&format!("{}/rest/v1/{}", self.url, table))?;
        {
            let mut pairs = endpoint.query_pairs_mut();
            for f in &filters {
                let (k, v) = f.as_query_pair();
                pairs.append_pair(&k, &v);
            }
        }
        let resp = self
            .http
            .delete(endpoint)
            .header("Prefer", "return=representation")
            .send()
            .await?;
        let status = resp.status();
        let body = resp.bytes().await?;
        if !status.is_success() {
            return Err(DbError::Http {
                status: status.as_u16(),
                body: String::from_utf8_lossy(&body).chars().take(500).collect(),
            }
            .into());
        }
        decode_rows(&body)
    }

    async fn storage_download(&self, bucket: &str, path: &str) -> Result<Vec<u8>> {
        let encoded = url::form_urlencoded::byte_serialize(path.as_bytes()).collect::<String>();
        let object_url = format!("{}/storage/v1/object/{}/{}", self.url, bucket, encoded);
        let resp = self
            .storage_http
            .get(&object_url)
            .header(AUTHORIZATION, format!("Bearer {}", self.key))
            .header("apikey", &self.key)
            .send()
            .await?;
        let status = resp.status();
        let bytes = resp.bytes().await?;
        if !status.is_success() {
            bail!(
                "storage download failed for {:?}: HTTP {} {}",
                path,
                status.as_u16(),
                String::from_utf8_lossy(&bytes)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        Ok(bytes.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_filter_and_content_range() {
        let f = Filter::In("id".into(), vec!["a".into(), "b".into()]);
        assert_eq!(f.as_query_pair(), ("id".into(), "in.(a,b)".into()));
        let mut hm = HeaderMap::new();
        hm.insert("content-range", HeaderValue::from_static("0-49/123"));
        assert_eq!(parse_content_range_count(&hm), Some(123));
    }
}
