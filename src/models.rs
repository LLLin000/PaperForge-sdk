//! Protocol models for PaperForge SDK 0.1.0.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

pub const PROTOCOL_VERSION: &str = "0.1.0";

pub const STATUS_SUCCEEDED: &str = "succeeded";
pub const STATUS_FAILED: &str = "failed";
pub const STATUS_CANCELLED: &str = "cancelled";
pub const STATUS_PARTIAL: &str = "partial";

pub const EVENT_STATE_STARTED: &str = "started";
pub const EVENT_STATE_PROGRESS: &str = "progress";
pub const EVENT_STATE_DONE: &str = "done";
pub const EVENT_STATE_FAILED: &str = "failed";
pub const EVENT_STATE_CANCELLED: &str = "cancelled";

fn default_protocol_version() -> String {
    PROTOCOL_VERSION.to_string()
}

fn default_true() -> bool {
    true
}

/// A file or directory produced or materialized by a tool.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Artifact {
    pub role: String,
    pub path: PathBuf,
    #[serde(default = "default_artifact_media_type")]
    pub media_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub metadata: Map<String, Value>,
}

fn default_artifact_media_type() -> String {
    "application/octet-stream".to_string()
}

impl Artifact {
    pub fn new(
        role: impl Into<String>,
        path: impl Into<PathBuf>,
        media_type: impl Into<String>,
    ) -> Self {
        Self {
            role: role.into(),
            path: path.into(),
            media_type: media_type.into(),
            bytes: None,
            sha256: None,
            metadata: Map::new(),
        }
    }

    pub fn with_bytes(mut self, bytes: u64) -> Self {
        self.bytes = Some(bytes);
        self
    }

    pub fn with_sha256(mut self, sha256: impl Into<String>) -> Self {
        self.sha256 = Some(sha256.into());
        self
    }

    pub fn with_metadata(mut self, metadata: Map<String, Value>) -> Self {
        self.metadata = metadata;
        self
    }
}

/// Machine-readable failure information.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ErrorInfo {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub details: Map<String, Value>,
}

impl ErrorInfo {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            stage: None,
            retryable: false,
            remediation: None,
            details: Map::new(),
        }
    }

    pub fn with_stage(mut self, stage: impl Into<String>) -> Self {
        self.stage = Some(stage.into());
        self
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn with_remediation(mut self, remediation: impl Into<String>) -> Self {
        self.remediation = Some(remediation.into());
        self
    }

    pub fn with_details(mut self, details: Map<String, Value>) -> Self {
        self.details = details;
        self
    }
}

/// Unified result envelope returned by every SDK run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RunResult {
    #[serde(default = "default_protocol_version")]
    pub protocol_version: String,
    #[serde(default)]
    pub tool: String,
    #[serde(default)]
    pub tool_version: String,
    #[serde(default)]
    pub job_id: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub artifacts: Vec<Artifact>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub metrics: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub error: Option<ErrorInfo>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub metadata: Map<String, Value>,
}

impl Default for RunResult {
    fn default() -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION.to_string(),
            tool: String::new(),
            tool_version: String::new(),
            job_id: String::new(),
            status: STATUS_FAILED.to_string(),
            artifacts: Vec::new(),
            metrics: Map::new(),
            warnings: Vec::new(),
            error: None,
            metadata: Map::new(),
        }
    }
}

impl RunResult {
    pub fn is_ok(&self) -> bool {
        matches!(self.status.as_str(), STATUS_SUCCEEDED | STATUS_PARTIAL)
    }

    pub fn artifact(&self, role: &str) -> Option<&Artifact> {
        self.artifacts.iter().find(|artifact| artifact.role == role)
    }

    pub fn artifacts_of(&self, role: &str) -> Vec<&Artifact> {
        self.artifacts
            .iter()
            .filter(|artifact| artifact.role == role)
            .collect()
    }

    /// Convert a failed/cancelled result into an error; successful/partial results pass through.
    pub fn raise_for_status(self) -> Result<RunResult, Box<crate::error::PaperForgeError>> {
        if self.is_ok() {
            Ok(self)
        } else {
            Err(Box::new(crate::error::PaperForgeError { result: self }))
        }
    }

    pub fn to_json(&self) -> serde_json::Result<String> {
        serde_json::to_string(self)
    }

    pub fn to_json_pretty(&self) -> serde_json::Result<String> {
        serde_json::to_string_pretty(self)
    }
}

fn json_value<T: Serialize>(value: T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

/// Operation request passed to `PaperForgeClient::run`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolRequest {
    #[serde(default = "default_protocol_version")]
    pub protocol_version: String,
    pub operation: String,
    #[serde(default)]
    pub input: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<PathBuf>,
    #[serde(default)]
    pub options: Map<String, Value>,
    #[serde(default)]
    pub metadata: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
}

impl ToolRequest {
    pub fn new(operation: impl Into<String>) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION.to_string(),
            operation: operation.into(),
            input: Map::new(),
            output_dir: None,
            options: Map::new(),
            metadata: Map::new(),
            job_id: None,
        }
    }

    pub fn ocr_parse(source: impl AsRef<Path>, bundle_dir: impl AsRef<Path>) -> Self {
        let mut request = Self::new("ocr.parse").input_path(source);
        request.output_dir = Some(bundle_dir.as_ref().to_path_buf());
        request
    }

    pub fn ocr_parse_default(source: impl AsRef<Path>) -> Self {
        Self::new("ocr.parse").input_path(source)
    }

    pub fn trans_translate(pdf: impl AsRef<Path>, output_dir: impl AsRef<Path>) -> Self {
        Self::new("trans.translate")
            .input_path(pdf)
            .output_dir(output_dir)
    }

    pub fn fetch_search(query: impl Into<String>) -> Self {
        Self::new("fetch.search").input_string("query", query)
    }

    pub fn fetch_fetch(identifiers: &[String], output_dir: impl AsRef<Path>) -> Self {
        let mut request = Self::new("fetch.fetch").output_dir(output_dir);
        request.input.insert(
            "identifiers".to_string(),
            Value::Array(
                identifiers
                    .iter()
                    .map(|id| Value::String(id.clone()))
                    .collect(),
            ),
        );
        request
    }

    pub fn input_path(mut self, path: impl AsRef<Path>) -> Self {
        self.input.insert(
            "path".to_string(),
            Value::String(path.as_ref().to_string_lossy().into_owned()),
        );
        self
    }

    pub fn input_string(mut self, key: &str, value: impl Into<String>) -> Self {
        self.input
            .insert(key.to_string(), Value::String(value.into()));
        self
    }

    pub fn input_value(mut self, key: &str, value: impl Serialize) -> Self {
        self.input.insert(key.to_string(), json_value(value));
        self
    }

    pub fn output_dir(mut self, path: impl AsRef<Path>) -> Self {
        self.output_dir = Some(path.as_ref().to_path_buf());
        self
    }

    pub fn option(mut self, key: &str, value: impl Serialize) -> Self {
        self.options.insert(key.to_string(), json_value(value));
        self
    }

    pub fn metadata(mut self, key: &str, value: impl Serialize) -> Self {
        self.metadata.insert(key.to_string(), json_value(value));
        self
    }

    pub fn job_id(mut self, job_id: impl Into<String>) -> Self {
        self.job_id = Some(job_id.into());
        self
    }

    pub fn tool(&self) -> &str {
        self.operation.split('.').next().unwrap_or("")
    }
}

/// One event in the unified JSONL progress stream.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Event {
    #[serde(default = "default_protocol_version")]
    pub protocol_version: String,
    pub tool: String,
    pub job_id: String,
    pub seq: u64,
    pub timestamp: String,
    pub stage: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub payload: Map<String, Value>,
}

impl Event {
    pub fn to_json(&self) -> serde_json::Result<String> {
        serde_json::to_string(self)
    }

    pub fn from_json(line: &str) -> serde_json::Result<Event> {
        serde_json::from_str(line)
    }
}

/// Capability advertisement for one installed (or missing) tool.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCapability {
    #[serde(default = "default_protocol_version")]
    pub protocol_version: String,
    pub tool: String,
    #[serde(default)]
    pub tool_version: String,
    #[serde(default)]
    pub operations: Vec<String>,
    #[serde(default = "default_true")]
    pub available: bool,
    #[serde(default = "default_true")]
    pub supports_progress: bool,
    #[serde(default = "default_true")]
    pub supports_cancel: bool,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub details: Map<String, Value>,
}

impl ToolCapability {
    pub fn unavailable(
        tool: &str,
        operations: &[&str],
        program: &str,
        reason: impl Into<String>,
    ) -> Self {
        let mut details = Map::new();
        details.insert("program".to_string(), Value::String(program.to_string()));
        details.insert("reason".to_string(), Value::String(reason.into()));
        Self {
            protocol_version: PROTOCOL_VERSION.to_string(),
            tool: tool.to_string(),
            tool_version: String::new(),
            operations: operations.iter().map(|op| (*op).to_string()).collect(),
            available: false,
            supports_progress: true,
            supports_cancel: true,
            details,
        }
    }
}
