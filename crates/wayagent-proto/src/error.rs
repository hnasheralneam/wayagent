use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    ErrStaleState,
    ErrHumanControlActive,
    ErrPrivacyCurtain,
    ErrWindowNotFound,
    ErrRefNotFound,
    ErrTimeout,
    ErrInvalidAction,
    ErrPortalNotFound,
    ErrTakeoverNotFound,
    ErrInternal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_rev: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fresh_tree: Option<String>,
    /// How many actions of a batch ran before it was aborted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed_actions: Option<usize>,
}

impl WireError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            current_rev: None,
            fresh_tree: None,
            executed_actions: None,
        }
    }

    pub fn stale_state(expected: u64, current_rev: u64, fresh_tree: Option<String>) -> Self {
        Self {
            code: ErrorCode::ErrStaleState,
            message: format!("state_rev mismatch: expected {expected}, current {current_rev}"),
            current_rev: Some(current_rev),
            fresh_tree,
            executed_actions: None,
        }
    }
}

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("frame length {0} exceeds maximum {1}")]
    FrameTooLarge(usize, usize),
    #[error("truncated frame: expected {expected} bytes, got {actual}")]
    TruncatedFrame { expected: usize, actual: usize },
    #[error("invalid JSON payload: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid action: {0}")]
    InvalidAction(String),
}
