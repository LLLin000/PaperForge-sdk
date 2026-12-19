//! Built-in tool adapters (ocr, trans, fetch).

pub(crate) mod fetch;
pub(crate) mod ocr;
pub(crate) mod trans;

use crate::context::RunContext;
use crate::error::SdkError;
use crate::models::{RunResult, ToolCapability, ToolRequest, PROTOCOL_VERSION};
use crate::process::ToolCommand;
use serde_json::{Map, Value};
use std::process::Stdio;

pub(crate) trait Adapter {
    fn capability(&self) -> ToolCapability;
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

pub(crate) fn probe_tool(tool: &str, command: &ToolCommand, operations: &[&str]) -> ToolCapability {
    let mut process = command.command();
    process
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        process.creation_flags(CREATE_NO_WINDOW);
    }
    match process.output() {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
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
                available: output.status.success(),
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
