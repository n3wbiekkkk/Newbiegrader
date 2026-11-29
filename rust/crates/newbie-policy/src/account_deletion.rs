use newbie_db::DatabaseClient;
use serde_json::json;
use std::sync::Arc;
use thiserror::Error;

use crate::email_auth::{delete_identity, find_identity};

#[derive(Debug, Error)]
#[error("account deletion incomplete")]
pub struct DeletionIncomplete;

pub struct AccountDeletion {
    db: Arc<dyn DatabaseClient>,
    auth_url: String,
    auth_key: String,
}

impl AccountDeletion {
    pub fn new(db: Arc<dyn DatabaseClient>, auth_url: String, auth_key: String) -> Self {
        Self {
            db,
            auth_url,
            auth_key,
        }
    }

    pub async fn resume(
        &self,
        email: &str,
        auth_subject: Option<&str>,
    ) -> Result<(), DeletionIncomplete> {
        let subject = match auth_subject.filter(|s| !s.is_empty()) {
            Some(s) => Some(s.to_string()),
            None => find_identity(&self.auth_url, &self.auth_key, email)
                .await
                .map_err(|_| DeletionIncomplete)?,
        };
        if let Some(sub) = subject {
            delete_identity(&self.auth_url, &self.auth_key, &sub)
                .await
                .map_err(|_| DeletionIncomplete)?;
        }
        let res = self
            .db
            .rpc("account_delete_finish", json!({"p_email": email}))
            .await
            .map_err(|_| DeletionIncomplete)?;
        if res.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            return Err(DeletionIncomplete);
        }
        Ok(())
    }
}
