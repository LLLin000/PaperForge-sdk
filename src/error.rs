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
        let redacted_stderr = redact_secrets(stderr);
        let tail: String = {
            let mut start = redacted_stderr.len().saturating_sub(4000);
            while !redacted_stderr.is_char_boundary(start) && start < redacted_stderr.len() {
                start += 1;
            }
            redacted_stderr[start..].to_string()
        };
        details.insert("stderr".to_string(), Value::String(tail));
    }
    let redacted_message = redact_secrets(message);
    let mut error = ErrorInfo::new(code, redacted_message)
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

/// Redact common credential patterns (Bearer/Basic tokens, prefixed API keys,
/// and `api_key`/`token`/`password`/`secret` assignments) before surfacing
/// subprocess error text in protocol envelopes.
pub fn redact_secrets(text: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for line in text.split('\n') {
        lines.push(redact_line_secrets(line));
    }
    lines.join("\n")
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
}

fn redact_line_secrets(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let lower = line.to_ascii_lowercase();
    let mut i = 0usize;

    while i < bytes.len() {
        // 1. Authorization schemes: `Bearer <token>` / `Basic <token>`
        let scheme_len = if lower[i..].starts_with("bearer ") {
            Some(7)
        } else if lower[i..].starts_with("basic ") {
            Some(6)
        } else {
            None
        };
        if let Some(slen) = scheme_len {
            let boundary_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if boundary_ok {
                let mut val_start = i + slen;
                while val_start < bytes.len() && bytes[val_start] == b' ' {
                    val_start += 1;
                }
                let mut val_end = val_start;
                while val_end < bytes.len() && is_token_char(bytes[val_end]) {
                    val_end += 1;
                }
                if val_end.saturating_sub(val_start) >= 6 {
                    out.push_str(&line[i..val_start]);
                    out.push_str("[REDACTED]");
                    i = val_end;
                    continue;
                }
            }
        }

        // 2. Well-known prefixed keys (`sk-...`, `ghp_...`, `gho_...`, `github_pat_...`, `xoxb-...`)
        let prefix_match = (i == 0
            || !(bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'-' | b'_')))
            && [
                ("sk-", 12usize),
                ("ghp_", 12),
                ("gho_", 12),
                ("github_pat_", 16),
                ("xoxb-", 12),
                ("aiza", 20),
            ]
            .iter()
            .any(|(prefix, min_len)| {
                lower[i..].starts_with(prefix) && {
                    let mut end = i;
                    while end < bytes.len() && is_token_char(bytes[end]) {
                        end += 1;
                    }
                    end - i >= *min_len
                }
            });
        if prefix_match {
            let mut end = i;
            while end < bytes.len() && is_token_char(bytes[end]) {
                end += 1;
            }
            out.push_str("[REDACTED]");
            i = end;
            continue;
        }

        // 3. Key-value assignments like `api_key=xxx`, `"api_token": "xxx"`, `password=xxx`
        let kv_key = [
            "api_key",
            "apikey",
            "api_token",
            "access_token",
            "auth_token",
            "secret_key",
            "password",
        ]
        .iter()
        .find(|key| lower[i..].starts_with(**key));
        if let Some(key) = kv_key {
            let boundary_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let after_key = i + key.len();
            if boundary_ok && after_key < bytes.len() {
                let mut sep = after_key;
                if bytes[sep] == b'"' || bytes[sep] == b'\'' {
                    sep += 1;
                }
                while sep < bytes.len() && bytes[sep] == b' ' {
                    sep += 1;
                }
                if sep < bytes.len() && (bytes[sep] == b'=' || bytes[sep] == b':') {
                    sep += 1;
                    while sep < bytes.len() && bytes[sep] == b' ' {
                        sep += 1;
                    }
                    let quote = if sep < bytes.len() && (bytes[sep] == b'"' || bytes[sep] == b'\'')
                    {
                        let q = bytes[sep];
                        sep += 1;
                        Some(q)
                    } else {
                        None
                    };
                    let val_start = sep;
                    let mut val_end = val_start;
                    while val_end < bytes.len()
                        && match quote {
                            Some(q) => bytes[val_end] != q,
                            None => is_token_char(bytes[val_end]),
                        }
                    {
                        val_end += 1;
                    }
                    let val_lower = &lower[val_start..val_end];
                    let is_placeholder = val_lower.is_empty()
                        || matches!(
                            val_lower,
                            "none" | "null" | "true" | "false" | "missing" | "empty" | "[redacted]"
                        );
                    if !is_placeholder && val_end - val_start >= 4 {
                        out.push_str(&line[i..val_start]);
                        out.push_str("[REDACTED]");
                        if let Some(q) = quote {
                            if val_end < bytes.len() && bytes[val_end] == q {
                                out.push(q as char);
                                val_end += 1;
                            }
                        }
                        i = val_end;
                        continue;
                    }
                }
            }
        }

        // Advance one UTF-8 char
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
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

    #[test]
    fn redact_secrets_masks_credentials_and_preserves_prose() {
        assert_eq!(
            redact_secrets("Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.abc.def"),
            "Authorization: Bearer [REDACTED]"
        );
        assert_eq!(
            redact_secrets("Authorization: Basic dXNlcjpwYXNzMTIz"),
            "Authorization: Basic [REDACTED]"
        );
        assert_eq!(
            redact_secrets("failed with key sk-proj-1234567890abcdef in request"),
            "failed with key [REDACTED] in request"
        );
        assert_eq!(
            redact_secrets("token=sk-live-abcdef1234567890"),
            "token=[REDACTED]"
        );
        assert_eq!(
            redact_secrets("ghp_1234567890abcdef and github_pat_1234567890abcdef"),
            "[REDACTED] and [REDACTED]"
        );
        assert_eq!(
            redact_secrets("api_key=super_secret_value_123"),
            "api_key=[REDACTED]"
        );
        assert_eq!(
            redact_secrets(r#"{"api_token": "tok_secret_9999", "ok": false}"#),
            r#"{"api_token": "[REDACTED]", "ok": false}"#
        );
        assert_eq!(
            redact_secrets("password=mysecretpass\nOPENAI_API_KEY=sk-1234567890abcdef"),
            "password=[REDACTED]\nOPENAI_API_KEY=[REDACTED]"
        );

        // Normal prose and non-secret placeholders must stay intact
        for prose in [
            "API key is missing",
            "HTTP 401 Unauthorized: provider requires a token",
            "api_key=none",
            "api_key=null",
            "password=missing",
            "api_key=[REDACTED]",
        ] {
            assert_eq!(redact_secrets(prose), prose, "should preserve `{prose}`");
        }
    }

    #[test]
    fn classify_process_failure_redacts_secrets_in_message_and_stderr() {
        let msg = "HTTP 401 Unauthorized: Bearer my_secret_bearer_token_99";
        let stderr = "debug: api_key=topsecret12345 key=sk-prod-1234567890abcdef";
        let (status, info) = classify_process_failure(msg, stderr, Some(1), "trans");
        assert_eq!(status, STATUS_FAILED);
        assert_eq!(info.code, "auth_missing");
        assert!(!info.message.contains("my_secret_bearer_token_99"));
        assert!(info.message.contains("Bearer [REDACTED]"));
        let err_stderr = info.details["stderr"].as_str().unwrap();
        assert!(!err_stderr.contains("topsecret12345"));
        assert!(!err_stderr.contains("sk-prod-1234567890abcdef"));
        assert!(err_stderr.contains("api_key=[REDACTED]"));
        assert!(err_stderr.contains("key=[REDACTED]"));
    }
}
