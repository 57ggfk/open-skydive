//! Conversation policy is metadata, not a native authorization receipt.
use crate::types::{ErrorCode, Result, SkydiveError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Confirmation {
    pub scope: String,
    pub confirmed: bool,
}
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPolicy {
    pub mode: String,
    pub confirmations: Vec<Confirmation>,
}
impl SessionPolicy {
    pub fn from_args(args: &Value) -> Result<Self> {
        let mode = args
            .get("sessionMode")
            .and_then(Value::as_str)
            .unwrap_or("unattended");
        if !["unattended", "key_steps"].contains(&mode) {
            return Err(SkydiveError::new(
                ErrorCode::InvalidRequest,
                "sessionMode must be unattended or key_steps",
            ));
        }
        let mut policy = Self {
            mode: mode.into(),
            confirmations: Vec::new(),
        };
        if let Some(record) = args.get("userConfirmation") {
            policy.record(record)?;
        }
        Ok(policy)
    }
    pub fn record(&mut self, record: &Value) -> Result<()> {
        let confirmation: Confirmation = serde_json::from_value(record.clone()).map_err(|_| {
            SkydiveError::new(
                ErrorCode::InvalidRequest,
                "userConfirmation requires scope and confirmed",
            )
        })?;
        if confirmation.scope.trim().is_empty()
            || confirmation.scope.len() > 1024
            || self.confirmations.len() >= 128
        {
            return Err(SkydiveError::new(
                ErrorCode::InvalidRequest,
                "confirmation scope must be 1..1024 bytes; at most 128 records",
            ));
        }
        self.confirmations.push(confirmation);
        Ok(())
    }
}
