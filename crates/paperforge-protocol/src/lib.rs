//! Pure serde protocol envelopes and shared IR DTOs for PaperForge (protocol 0.1.0).
//!
//! This crate intentionally depends only on `serde` and `serde_json` so every
//! tool in the PaperForge ecosystem (`fetch`, `ocr`, `trans`, `embed`,
//! `ground`, `zotero`, and daemon hosts) can share the same wire types with
//! minimal compile overhead.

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

fn default_artifact_media_type() -> String {
    "application/octet-stream".to_string()
}

fn json_value<T: Serialize>(value: T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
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
    pub fn raise_for_status(self) -> Result<RunResult, Box<PaperForgeError>> {
        if self.is_ok() {
            Ok(self)
        } else {
            Err(Box::new(PaperForgeError { result: self }))
        }
    }

    pub fn to_json(&self) -> serde_json::Result<String> {
        serde_json::to_string(self)
    }

    pub fn to_json_pretty(&self) -> serde_json::Result<String> {
        serde_json::to_string_pretty(self)
    }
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

    pub fn trans_render(
        pdf: impl AsRef<Path>,
        bundle_dir: impl AsRef<Path>,
        cache_path: impl AsRef<Path>,
        output_dir: impl AsRef<Path>,
    ) -> Self {
        Self::new("trans.render")
            .input_path(pdf)
            .output_dir(output_dir)
            .option(
                "bundle_dir",
                bundle_dir.as_ref().to_string_lossy().into_owned(),
            )
            .option("cache", cache_path.as_ref().to_string_lossy().into_owned())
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

    pub fn embed_index(input_jsonl: impl AsRef<Path>, db_path: impl AsRef<Path>) -> Self {
        Self::new("embed.index")
            .input_path(input_jsonl)
            .option("db", db_path.as_ref().to_string_lossy().into_owned())
    }

    pub fn embed_search(query: impl Into<String>, db_path: impl AsRef<Path>) -> Self {
        Self::new("embed.search")
            .input_string("query", query)
            .option("db", db_path.as_ref().to_string_lossy().into_owned())
    }

    pub fn embed_relations(doc_id: impl Into<String>, db_path: impl AsRef<Path>) -> Self {
        Self::new("embed.relations")
            .input_string("doc_id", doc_id)
            .option("db", db_path.as_ref().to_string_lossy().into_owned())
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

// ---------------------------------------------------------------------------
// Shared additive IR & domain DTOs
// ---------------------------------------------------------------------------

/// Lightweight structural block within a [`DocumentIR`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct DocumentBlock {
    pub block_id: String,
    pub page: u32,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bbox: Option<[f64; 4]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub section_path: Vec<String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub metadata: Map<String, Value>,
}

/// Host-agnostic structured document representation shared across OCR, ground,
/// translation, and retrieval crates.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DocumentIR {
    #[serde(default = "default_protocol_version")]
    pub protocol_version: String,
    pub doc_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<PathBuf>,
    #[serde(default)]
    pub page_count: u32,
    #[serde(default)]
    pub blocks: Vec<DocumentBlock>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub metadata: Map<String, Value>,
}

impl Default for DocumentIR {
    fn default() -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION.to_string(),
            doc_id: String::new(),
            title: None,
            source_path: None,
            page_count: 0,
            blocks: Vec::new(),
            metadata: Map::new(),
        }
    }
}

/// Bibliographic record exchanged between Zotero, fetch, and host libraries.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct BibItem {
    pub item_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cite_key: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub authors: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub venue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arxiv_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, rename = "abstract", skip_serializing_if = "Option::is_none")]
    pub abstract_text: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collections: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub metadata: Map<String, Value>,
}

/// Verified citation/evidence anchor mapping extracted text back to a PDF region.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct GroundingAnchor {
    pub anchor_id: String,
    pub doc_id: String,
    pub page: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bbox: Option<[f64; 4]>,
    #[serde(default)]
    pub quote: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub metadata: Map<String, Value>,
}

/// Sidecar container carrying grounding anchors for one source document.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AnnotationSidecar {
    #[serde(default = "default_protocol_version")]
    pub protocol_version: String,
    pub doc_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_hash: Option<String>,
    #[serde(default)]
    pub anchors: Vec<GroundingAnchor>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub metadata: Map<String, Value>,
}

impl Default for AnnotationSidecar {
    fn default() -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION.to_string(),
            doc_id: String::new(),
            source_hash: None,
            anchors: Vec::new(),
            metadata: Map::new(),
        }
    }
}

/// Atomic retrieval unit shared between document extraction and embedding/search engines.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct RetrievalUnit {
    pub doc_id: String,
    pub unit_id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub section_path: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_id: Option<String>,
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub metadata: Map<String, Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ir_dtos_roundtrip_json() {
        let doc = DocumentIR {
            doc_id: "doc-1".to_string(),
            title: Some("Sample Paper".to_string()),
            source_path: Some(PathBuf::from("paper.pdf")),
            page_count: 10,
            blocks: vec![DocumentBlock {
                block_id: "b-1".to_string(),
                page: 1,
                role: "body".to_string(),
                text: "Hello world".to_string(),
                bbox: Some([0.0, 0.0, 100.0, 20.0]),
                section_path: vec!["Introduction".to_string()],
                metadata: Map::new(),
            }],
            ..DocumentIR::default()
        };
        let encoded = serde_json::to_string(&doc).unwrap();
        let decoded: DocumentIR = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, doc);

        let bib = BibItem {
            item_key: "ABCD1234".to_string(),
            cite_key: Some("smith2026".to_string()),
            title: "Medical AI".to_string(),
            authors: vec!["Smith, Alice".to_string()],
            year: Some(2026),
            doi: Some("10.1000/test".to_string()),
            abstract_text: Some("Summary".to_string()),
            ..BibItem::default()
        };
        let bib_json = serde_json::to_value(&bib).unwrap();
        assert_eq!(bib_json["abstract"], "Summary");
        let decoded_bib: BibItem = serde_json::from_value(bib_json).unwrap();
        assert_eq!(decoded_bib, bib);

        let sidecar = AnnotationSidecar {
            doc_id: "doc-1".to_string(),
            source_hash: Some("deadbeef".to_string()),
            anchors: vec![GroundingAnchor {
                anchor_id: "a-1".to_string(),
                doc_id: "doc-1".to_string(),
                page: 2,
                block_id: Some("b-1".to_string()),
                bbox: Some([10.0, 20.0, 200.0, 40.0]),
                quote: "key finding".to_string(),
                confidence: Some(0.95),
                method: Some("exact".to_string()),
                metadata: Map::new(),
            }],
            ..AnnotationSidecar::default()
        };
        let decoded_sidecar: AnnotationSidecar =
            serde_json::from_str(&serde_json::to_string(&sidecar).unwrap()).unwrap();
        assert_eq!(decoded_sidecar, sidecar);

        let unit = RetrievalUnit {
            doc_id: "doc-1".to_string(),
            unit_id: "u-1".to_string(),
            kind: "body".to_string(),
            section_path: vec!["Results".to_string()],
            page: Some(3),
            block_id: Some("b-7".to_string()),
            text: "Sensitivity was 94%.".to_string(),
            metadata: Map::new(),
        };
        let decoded_unit: RetrievalUnit =
            serde_json::from_str(&serde_json::to_string(&unit).unwrap()).unwrap();
        assert_eq!(decoded_unit, unit);
    }
}
