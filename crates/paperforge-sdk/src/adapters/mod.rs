//! Pluggable tool adapter trait and built-in adapters (`ocr`, `trans`, `fetch`, `embed`).

pub(crate) mod embed;
pub(crate) mod fetch;
pub(crate) mod ocr;
pub(crate) mod trans;

use crate::context::RunContext;
use crate::error::SdkError;
use crate::models::{RunResult, ToolCapability, ToolRequest, PROTOCOL_VERSION};
use crate::process::{run_capture, ToolCommand};
use serde_json::{Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Pluggable contract for any PaperForge tool or custom adapter.
///
/// Built-in adapters (`ocr`, `trans`, `fetch`, `embed`) and external/third-party tools
/// both implement `ToolAdapter` and register with [`crate::PaperForgeClient`].
pub trait ToolAdapter: Send + Sync {
    /// Canonical tool prefix matching `<tool>.<verb>` operations (e.g. `"ocr"`).
    fn tool_name(&self) -> &str;

    /// Probe availability, version, and advertised operations for this tool.
    fn capability(&self) -> ToolCapability;

    /// Execute one protocol operation for this tool.
    fn run(&self, request: &ToolRequest, ctx: &mut RunContext<'_>) -> Result<RunResult, SdkError>;
}

pub(crate) fn resolve_command(
    explicit: Option<ToolCommand>,
    env_var: &str,
    default_program: &str,
) -> ToolCommand {
    if let Some(command) = explicit {
        return command;
    }
    if let Ok(value) = std::env::var(env_var) {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return ToolCommand::new(trimmed);
        }
    }
    ToolCommand::new(default_program)
}

/// Probe a CLI tool via `--version` with a bounded timeout (5 s) so hung or
/// antivirus-stalled binaries never deadlock capability discovery.
pub fn probe_tool(tool: &str, command: &ToolCommand, operations: &[&str]) -> ToolCapability {
    let mut process = command.command();
    process.arg("--version");
    match run_capture(&mut process, None, Some(PROBE_TIMEOUT), &[]) {
        Ok((output, stdout_raw)) => {
            if output.timed_out {
                return ToolCapability::unavailable(
                    tool,
                    operations,
                    &command.program_display(),
                    format!("version probe timed out after {}s", PROBE_TIMEOUT.as_secs()),
                );
            }
            let stdout = stdout_raw.trim().to_string();
            let stderr = output.stderr.trim().to_string();
            let text = if stdout.is_empty() {
                stderr.clone()
            } else {
                stdout
            };
            let version = parse_version(&text);
            let mut details = Map::new();
            details.insert(
                "program".to_string(),
                Value::String(command.program_display()),
            );
            if !text.is_empty() {
                details.insert(
                    "version_output".to_string(),
                    Value::String(text.trim().to_string()),
                );
            }
            ToolCapability {
                protocol_version: PROTOCOL_VERSION.to_string(),
                tool: tool.to_string(),
                tool_version: version,
                operations: operations.iter().map(|op| (*op).to_string()).collect(),
                available: output.returncode == Some(0),
                supports_progress: true,
                supports_cancel: true,
                details,
            }
        }
        Err(error) => ToolCapability::unavailable(
            tool,
            operations,
            &command.program_display(),
            error.to_string(),
        ),
    }
}

fn parse_version(text: &str) -> String {
    for line in text.lines() {
        if let Some(token) = line.split_whitespace().rev().find(|token| {
            token.chars().any(|ch| ch.is_ascii_digit())
                && token
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | '+'))
        }) {
            return token.trim_start_matches('v').to_string();
        }
    }
    "unknown".to_string()
}

pub(crate) fn process_failure(operation: &str, output: crate::process::ProcessOutput) -> SdkError {
    let detail = output
        .stderr
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("{operation} exited with code {:?}", output.returncode));
    SdkError::Process {
        message: detail,
        returncode: output.returncode,
        stderr: output.stderr,
        cancelled: false,
        timed_out: false,
    }
}

pub(crate) fn value_string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn probe_help_text(command: &ToolCommand, subcommand: &str) -> String {
    let mut process = command.command();
    process.arg(subcommand).arg("--help");
    match run_capture(&mut process, None, Some(Duration::from_secs(5)), &[]) {
        Ok((output, stdout)) => format!("{stdout}\n{}", output.stderr).to_ascii_lowercase(),
        Err(_) => String::new(),
    }
}

pub(crate) struct TempFileGuard(pub(crate) PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub(crate) fn write_secret_temp_json_with_fallback(
    prefix: &str,
    job_id: &str,
    obj: &Map<String, Value>,
    fallback_dir: Option<&Path>,
) -> Result<(PathBuf, TempFileGuard), SdkError> {
    let safe_id: String = job_id
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        .collect();
    let id_part = if safe_id.is_empty() { "job" } else { &safe_id };
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let file_name = format!(
        "paperforge-sdk-{prefix}-{}-{id_part}-{seq}-{nanos}.json",
        std::process::id(),
    );
    let payload = serde_json::to_vec(obj)?;

    let mut dirs: Vec<PathBuf> = vec![std::env::temp_dir()];
    if let Some(dir) = fallback_dir {
        if dir.is_dir() && dirs.first().map(|first| first != dir).unwrap_or(true) {
            dirs.push(dir.to_path_buf());
        }
    }

    let mut last_error: Option<SdkError> = None;
    for dir in dirs {
        let path = dir.join(&file_name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(mut file) => {
                file.write_all(&payload).map_err(|error| {
                    let _ = std::fs::remove_file(&path);
                    SdkError::internal(format!(
                        "failed to write temp file {}: {error}",
                        path.display()
                    ))
                })?;
                file.flush().map_err(|error| {
                    let _ = std::fs::remove_file(&path);
                    SdkError::internal(format!(
                        "failed to flush temp file {}: {error}",
                        path.display()
                    ))
                })?;
                return Ok((path.clone(), TempFileGuard(path)));
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                last_error = Some(SdkError::internal(format!(
                    "failed to create temp file {}: {error}",
                    path.display()
                )));
            }
            Err(error) => {
                return Err(SdkError::internal(format!(
                    "failed to create temp file {}: {error}",
                    path.display()
                )));
            }
        }
    }
    Err(last_error.unwrap_or_else(|| SdkError::internal("failed to create secret temp file")))
}
