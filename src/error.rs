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
    if combined.contains("invalid input") || combined.contains("not a readable pdf") {
        code = "invalid_input";
    } else if combined.contains("rate limited") || combined.contains("http 429") {
        code = "rate_limited";
        retryable = true;
    } else if combined.contains("manual action") || combined.contains("manual_required") {
        code = "manual_required";
    } else if combined.contains("blocked_by_host")
        || (combined.contains("host ") && combined.contains(" blocked for "))
    {
        code = "blocked_by_host";
        retryable = true;
    } else if combined.contains("timeout")
        || combined.contains("timed out")
        || combined.contains("http 408")
        || combined.contains("http 504")
    {
        code = "timeout";
        retryable = true;
    } else if combined.contains("auth error")
        || combined.contains("http 401")
        || combined.contains("http 403")
        || combined.contains("requires a token")
        || combined.contains("api key is missing")
    {
        code = "auth_missing";
    } else if combined.contains("config error") || combined.contains("invalid config") {
        code = "config_error";
    } else if combined.contains("permission denied") {
        code = "permission_denied";
    } else if combined.contains("network error")
        || combined.contains("http error")
        || combined.contains("connection refused")
        || combined.contains("http 500")
        || combined.contains("http 502")
        || combined.contains("http 503")
        || combined.contains("http 529")
    {
        code = "network_error";
        retryable = true;
    } else if combined.contains("verification failed")
        || combined.contains("verify_rejected")
        || combined.contains("consistency check failed")
        || combined.contains("inconsistent bundle")
    {
        code = "verification_failed";
    } else if combined.contains("not entitled") || combined.contains("not_entitled") {
        code = "not_entitled";
    } else if combined.contains("no module named") || combined.contains("modulenotfounderror") {
        code = "not_installed";
    } else if combined.contains("no suitable font") || combined.contains("pdf file not found") {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_process_failure_maps_tool_errors() {
        let cases = [
            ("HTTP 429 Too Many Requests", "rate_limited", true),
            ("Rate limited by upstream", "rate_limited", true),
            ("HTTP 408 Request Timeout", "timeout", true),
            ("HTTP 504 Gateway Timeout", "timeout", true),
            ("operation timed out", "timeout", true),
            ("HTTP 401 Unauthorized", "auth_missing", false),
            ("HTTP 403 Forbidden", "auth_missing", false),
            ("provider requires a token", "auth_missing", false),
            ("API key is missing", "auth_missing", false),
            ("auth error: expired", "auth_missing", false),
            ("config error: bad model", "config_error", false),
            ("invalid config in TOML", "config_error", false),
            (
                "Permission denied writing output",
                "permission_denied",
                false,
            ),
            ("network error during upload", "network_error", true),
            ("HTTP error while fetching", "network_error", true),
            ("Connection refused by localhost", "network_error", true),
            ("HTTP 500 Internal Server Error", "network_error", true),
            ("HTTP 502 Bad Gateway", "network_error", true),
            ("HTTP 503 Service Unavailable", "network_error", true),
            ("HTTP 529 Overloaded", "network_error", true),
            ("verification failed for hash", "verification_failed", false),
            ("verify_rejected: bad pdf", "verification_failed", false),
            ("consistency check failed", "verification_failed", false),
            ("inconsistent bundle detected", "verification_failed", false),
            ("invalid input: bad flag", "invalid_input", false),
            ("not a readable PDF", "invalid_input", false),
            ("no suitable font installed", "not_found", false),
            ("PDF file not found: x.pdf", "not_found", false),
            ("No module named 'foo'", "not_installed", false),
            ("ModuleNotFoundError: bar", "not_installed", false),
            ("NOT ENTITLED", "not_entitled", false),
            ("manual action needed", "manual_required", false),
        ];
        for (message, expected_code, expected_retryable) in cases {
            let (status, info) = classify_process_failure(message, "", Some(1), "test");
            assert_eq!(status, STATUS_FAILED, "for {message}");
            assert_eq!(info.code, expected_code, "for {message}");
            assert_eq!(info.retryable, expected_retryable, "for {message}");
        }
    }
}
