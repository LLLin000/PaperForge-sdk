//! SDK error types and mapping to protocol errors.

use serde_json::{Map, Value};
use thiserror::Error;

use crate::models::{ErrorInfo, RunResult, STATUS_CANCELLED, STATUS_FAILED};

#[derive(Debug, Error)]
pub enum SdkError {
    #[error("{0}")]
    InvalidInput(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    PermissionDenied(String),
    #[error("{0}")]
    NotInstalled(String),
    #[error("{0}")]
    Cancelled(String),
    #[error("{0}")]
    Timeout(String),
    #[error("{0}")]
    Provider(String),
    #[error("{0}")]
    Verification(String),
    #[error("{0}")]
    Internal(String),
    #[error("process failed: {message}")]
    Process {
        message: String,
        returncode: Option<i32>,
        stderr: String,
        cancelled: bool,
        timed_out: bool,
    },
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

impl SdkError {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::InvalidInput(message.into())
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::NotFound(message.into())
    }

    pub fn not_installed(message: impl Into<String>) -> Self {
        Self::NotInstalled(message.into())
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }

    pub fn classify(&self, stage: &str) -> (String, ErrorInfo) {
        match self {
            Self::InvalidInput(message) => (
                STATUS_FAILED.to_string(),
                ErrorInfo::new("invalid_input", message).with_stage(stage),
            ),
            Self::NotFound(message) => (
                STATUS_FAILED.to_string(),
                ErrorInfo::new("not_found", message).with_stage(stage),
            ),
            Self::PermissionDenied(message) => (
                STATUS_FAILED.to_string(),
                ErrorInfo::new("permission_denied", message).with_stage(stage),
            ),
            Self::NotInstalled(message) => (
                STATUS_FAILED.to_string(),
                ErrorInfo::new("not_installed", message)
                    .with_stage(stage)
                    .with_remediation("Install the tool or configure its executable path."),
            ),
            Self::Cancelled(message) => (
                STATUS_CANCELLED.to_string(),
                ErrorInfo::new("cancelled", message).with_stage(stage),
            ),
            Self::Timeout(message) => (
                STATUS_FAILED.to_string(),
                ErrorInfo::new("timeout", message)
                    .with_stage(stage)
                    .with_retryable(true),
            ),
            Self::Provider(message) => (
                STATUS_FAILED.to_string(),
                ErrorInfo::new("provider_error", message).with_stage(stage),
            ),
            Self::Verification(message) => (
                STATUS_FAILED.to_string(),
                ErrorInfo::new("verification_failed", message).with_stage(stage),
            ),
            Self::Internal(message) => (
                STATUS_FAILED.to_string(),
                ErrorInfo::new("internal", message).with_stage(stage),
            ),
            Self::Process {
                message,
                returncode,
                stderr,
                cancelled,
                timed_out,
            } => {
                if *cancelled {
                    return (
                        STATUS_CANCELLED.to_string(),
                        ErrorInfo::new("cancelled", message).with_stage(stage),
                    );
                }
                if *timed_out {
                    return (
                        STATUS_FAILED.to_string(),
                        ErrorInfo::new("timeout", message)
                            .with_stage(stage)
                            .with_retryable(true),
                    );
                }
                classify_process_failure(message, stderr, *returncode, stage)
            }
            Self::Io(error) => (
                STATUS_FAILED.to_string(),
                ErrorInfo::new("internal", error.to_string()).with_stage(stage),
            ),
            Self::Json(error) => (
                STATUS_FAILED.to_string(),
                ErrorInfo::new("internal", error.to_string()).with_stage(stage),
            ),
        }
    }
}

fn classify_process_failure(
    message: &str,
    stderr: &str,
    returncode: Option<i32>,
    stage: &str,
) -> (String, ErrorInfo) {
    let combined = format!("{message}\n{stderr}").to_ascii_lowercase();
    let mut code = "provider_error";
    let mut retryable = false;
    if combined.contains("invalid input") {
        code = "invalid_input";
    } else if combined.contains("rate limited") {
        code = "rate_limited";
        retryable = true;
    } else if combined.contains("timeout") || combined.contains("timed out") {
        code = "timeout";
        retryable = true;
    } else if combined.contains("auth error") {
        code = "auth_missing";
    } else if combined.contains("config error") {
        code = "config_error";
    } else if combined.contains("network error") || combined.contains("http error") {
        code = "network_error";
        retryable = true;
    } else if combined.contains("verification failed") || combined.contains("verify_rejected") {
        code = "verification_failed";
    } else if combined.contains("not entitled") || combined.contains("not_entitled") {
        code = "not_entitled";
    } else if combined.contains("manual action") || combined.contains("manual_required") {
        code = "manual_required";
    } else if combined.contains("no module named") || combined.contains("modulenotfounderror") {
        code = "not_installed";
    } else if combined.contains("no suitable font")
        || combined.contains("pdf file not found")
        || combined.contains("not a readable pdf")
    {
        code = "not_found";
    }

    let mut details = Map::new();
    if let Some(code) = returncode {
        details.insert("returncode".to_string(), Value::from(code));
    }
    if !stderr.is_empty() {
        let tail: String = {
            let mut start = stderr.len().saturating_sub(4000);
            while !stderr.is_char_boundary(start) && start < stderr.len() {
                start += 1;
            }
            stderr[start..].to_string()
        };
        details.insert("stderr".to_string(), Value::String(tail));
    }
    let mut error = ErrorInfo::new(code, message)
        .with_stage(stage)
        .with_retryable(retryable)
        .with_details(details);
    if code == "auth_missing" {
        error = error.with_remediation("Inspect the tool's session/auth configuration.");
    }
    if code == "not_installed" {
        error = error.with_remediation("Install the missing tool or Python package.");
    }
    (STATUS_FAILED.to_string(), error)
}

/// Error returned by `RunResult::raise_for_status`.
#[derive(Debug, Clone)]
pub struct PaperForgeError {
    pub result: RunResult,
}

impl std::fmt::Display for PaperForgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.result.error {
            Some(error) => write!(f, "{}: {}", error.code, error.message),
            None => write!(f, "{} run {}", self.result.tool, self.result.status),
        }
    }
}

impl std::error::Error for PaperForgeError {}
