pub mod admin;
pub mod auth;
pub mod contests;
pub mod history;
pub mod judge;
pub mod problems;

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use serde_json::{json, Value};

pub fn api_err(status: StatusCode, detail: impl Into<String>) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"detail": detail.into()})))
}

pub async fn api_unknown() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"detail": "unknown api endpoint"})),
    )
}
