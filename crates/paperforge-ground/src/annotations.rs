//! Non-destructive sidecar `annotations.jsonl` model, validation, and atomic I/O.
//!
//! Mirrors `paperforge/services/annotations_service.py`: source PDFs are never
//! mutated; annotations live in an append-only event log (`add`/`update`/`delete`)
//! with normalized `[0..1]` rects, clamped styles, and corrupt-line resilience.

use paperforge_protocol::{AnnotationSidecar, GroundingAnchor};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const VALID_KINDS: &[&str] = &[
    "highlight",
    "underline",
    "strikethrough",
    "area",
    "note",
    "textbox",
    "shape",
    "ink",
    "margin",
    "visual",
];

pub const VALID_INTENTS: &[&str] = &["evidence", "question", "method", "quote", "general"];

pub const VALID_COLORS: &[&str] = &[
    "yellow",
    "green",
    "blue",
    "pink",
    "red",
    "purple",
    "ink",
    "gray",
    "transparent",
];

pub const VALID_AUTHORS: &[&str] = &["user", "agent"];

pub const VALID_SHAPE_TYPES: &[&str] = &["rect", "ellipse", "arrow", "line"];

pub const COMPACT_MIN_LINES: usize = 100;

/// Default time-to-live (milliseconds) for ephemeral agent grounding pointers.
pub const DEFAULT_POINTER_TTL_MS: u64 = 4_000;

fn default_pointer_ttl_ms() -> u64 {
    DEFAULT_POINTER_TTL_MS
}

/// Ephemeral, non-persisted highlight pointer for live MCP/agent grounding.
///
/// Inspired by `darkline`'s `show` pointer overlay: agents can direct the
/// reader's eye to grounded passages without mutating `annotations.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShowPointer {
    pub page: u32,
    pub rects: Vec<[f64; 4]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default = "default_pointer_ttl_ms")]
    pub ttl_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl ShowPointer {
    pub fn new(page: u32, rects: Vec<[f64; 4]>) -> Self {
        Self {
            page,
            rects,
            label: None,
            ttl_ms: DEFAULT_POINTER_TTL_MS,
            source: None,
        }
    }

    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    pub fn with_ttl_ms(mut self, ttl_ms: u64) -> Self {
        self.ttl_ms = ttl_ms;
        self
    }

    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// Validate `page >= 1` and non-empty `rects`, clamping coordinates to `[0.0, 1.0]`.
    pub fn validate_and_normalize(&mut self) -> Result<(), AnnotationError> {
        if self.page < 1 {
            return Err(AnnotationError::InvalidPage(self.page));
        }
        if self.rects.is_empty() {
            return Err(AnnotationError::EmptyRects);
        }
        self.rects = normalize_rects(&self.rects)?;
        Ok(())
    }

    /// Validate and normalize in place, returning `self`.
    pub fn validated(mut self) -> Result<Self, AnnotationError> {
        self.validate_and_normalize()?;
        Ok(self)
    }
}

static ANN_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Error returned when validating or persisting sidecar annotations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnnotationError {
    InvalidPage(u32),
    InvalidKind(String),
    InvalidIntent(String),
    InvalidColor(String),
    InvalidAuthor(String),
    InvalidRect(String),
    EmptyRects,
    InvalidStyle(String),
    MissingAnnotationId(String),
    RevisionConflict { expected: u64, actual: u64 },
    Io(String),
    Json(String),
}

impl fmt::Display for AnnotationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPage(p) => write!(f, "page must be >= 1, got {p}"),
            Self::InvalidKind(k) => write!(f, "unsupported annotation kind {k:?}"),
            Self::InvalidIntent(i) => write!(f, "unsupported annotation intent {i:?}"),
            Self::InvalidColor(c) => write!(f, "unsupported annotation color {c:?}"),
            Self::InvalidAuthor(a) => write!(f, "unsupported annotation author {a:?}"),
            Self::InvalidRect(msg) => write!(f, "invalid rect: {msg}"),
            Self::EmptyRects => write!(f, "rects must contain at least one [x0, y0, x1, y1] box"),
            Self::InvalidStyle(msg) => write!(f, "invalid style: {msg}"),
            Self::MissingAnnotationId(id) => write!(f, "annotation not found: {id}"),
            Self::RevisionConflict { expected, actual } => write!(
                f,
                "annotation sidecar revision conflict: expected rev {expected}, actual rev {actual}"
            ),
            Self::Io(msg) => write!(f, "I/O error: {msg}"),
            Self::Json(msg) => write!(f, "JSON error: {msg}"),
        }
    }
}

impl std::error::Error for AnnotationError {}

impl From<std::io::Error> for AnnotationError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

impl From<serde_json::Error> for AnnotationError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err.to_string())
    }
}

/// Supported annotation kinds matching `VALID_KINDS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AnnotationKind {
    #[default]
    Highlight,
    Underline,
    Strikethrough,
    Area,
    Note,
    Textbox,
    Shape,
    Ink,
    Margin,
    Visual,
}

impl AnnotationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Highlight => "highlight",
            Self::Underline => "underline",
            Self::Strikethrough => "strikethrough",
            Self::Area => "area",
            Self::Note => "note",
            Self::Textbox => "textbox",
            Self::Shape => "shape",
            Self::Ink => "ink",
            Self::Margin => "margin",
            Self::Visual => "visual",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, AnnotationError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "highlight" => Ok(Self::Highlight),
            "underline" => Ok(Self::Underline),
            "strikethrough" => Ok(Self::Strikethrough),
            "area" => Ok(Self::Area),
            "note" => Ok(Self::Note),
            "textbox" => Ok(Self::Textbox),
            "shape" => Ok(Self::Shape),
            "ink" => Ok(Self::Ink),
            "margin" => Ok(Self::Margin),
            "visual" => Ok(Self::Visual),
            _ => Err(AnnotationError::InvalidKind(raw.to_owned())),
        }
    }
}

/// Semantic annotation intent matching `VALID_INTENTS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AnnotationIntent {
    Evidence,
    Question,
    Method,
    Quote,
    #[default]
    General,
}

impl AnnotationIntent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Evidence => "evidence",
            Self::Question => "question",
            Self::Method => "method",
            Self::Quote => "quote",
            Self::General => "general",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, AnnotationError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "evidence" => Ok(Self::Evidence),
            "question" => Ok(Self::Question),
            "method" => Ok(Self::Method),
            "quote" => Ok(Self::Quote),
            "general" => Ok(Self::General),
            _ => Err(AnnotationError::InvalidIntent(raw.to_owned())),
        }
    }
}

/// Annotation palette color matching `VALID_COLORS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AnnotationColor {
    #[default]
    Yellow,
    Green,
    Blue,
    Pink,
    Red,
    Purple,
    Ink,
    Gray,
    Transparent,
}

impl AnnotationColor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Yellow => "yellow",
            Self::Green => "green",
            Self::Blue => "blue",
            Self::Pink => "pink",
            Self::Red => "red",
            Self::Purple => "purple",
            Self::Ink => "ink",
            Self::Gray => "gray",
            Self::Transparent => "transparent",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, AnnotationError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "yellow" => Ok(Self::Yellow),
            "green" => Ok(Self::Green),
            "blue" => Ok(Self::Blue),
            "pink" => Ok(Self::Pink),
            "red" => Ok(Self::Red),
            "purple" => Ok(Self::Purple),
            "ink" => Ok(Self::Ink),
            "gray" => Ok(Self::Gray),
            "transparent" => Ok(Self::Transparent),
            _ => Err(AnnotationError::InvalidColor(raw.to_owned())),
        }
    }
}

/// Author of an annotation mark (`user` or `agent`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AnnotationAuthor {
    #[default]
    User,
    Agent,
}

impl AnnotationAuthor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Agent => "agent",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, AnnotationError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "user" => Ok(Self::User),
            "agent" => Ok(Self::Agent),
            _ => Err(AnnotationError::InvalidAuthor(raw.to_owned())),
        }
    }
}

/// Provenance verification status against live PDF SHA-256.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ProvenanceStatus {
    Verified,
    Changed,
    #[default]
    Unknown,
}

/// Optional visual styling metadata for `shape`, `ink`, `textbox`, etc.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct AnnotationStyle {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shape_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stroke_color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stroke_width: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_size: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opacity: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub points: Option<Vec<[f64; 2]>>,
}

impl AnnotationStyle {
    /// Validate and clamp style values matching `_normalize_style` in `annotations_service.py`.
    pub fn validate_and_normalize(&self) -> Result<Self, AnnotationError> {
        let mut out = Self::default();
        if let Some(ref st) = self.shape_type {
            let norm = st.trim().to_ascii_lowercase();
            if !VALID_SHAPE_TYPES.contains(&norm.as_str()) {
                return Err(AnnotationError::InvalidStyle(format!(
                    "unsupported shape_type {norm:?}"
                )));
            }
            out.shape_type = Some(norm);
        }
        if let Some(ref sc) = self.stroke_color {
            out.stroke_color = Some(sc.trim().to_owned());
        }
        if let Some(ref fc) = self.fill_color {
            out.fill_color = Some(fc.trim().to_owned());
        }
        if let Some(sw) = self.stroke_width {
            if !sw.is_finite() {
                return Err(AnnotationError::InvalidStyle(
                    "stroke_width must be finite".into(),
                ));
            }
            out.stroke_width = Some(round_decimals(sw.clamp(0.5, 16.0), 2));
        }
        if let Some(fs) = self.font_size {
            out.font_size = Some(fs.clamp(8, 48));
        }
        if let Some(op) = self.opacity {
            if !op.is_finite() {
                return Err(AnnotationError::InvalidStyle(
                    "opacity must be finite".into(),
                ));
            }
            out.opacity = Some(round_decimals(op.clamp(0.05, 1.0), 3));
        }
        if let Some(ref pts) = self.points {
            let mut norm_pts = Vec::with_capacity(pts.len());
            for &[px, py] in pts {
                if !px.is_finite() || !py.is_finite() {
                    return Err(AnnotationError::InvalidStyle(
                        "style.points must be finite".into(),
                    ));
                }
                norm_pts.push([
                    round_decimals(px.clamp(0.0, 1.0), 5),
                    round_decimals(py.clamp(0.0, 1.0), 5),
                ]);
            }
            out.points = Some(norm_pts);
        }
        Ok(out)
    }

    pub fn is_empty(&self) -> bool {
        self.shape_type.is_none()
            && self.stroke_color.is_none()
            && self.fill_color.is_none()
            && self.stroke_width.is_none()
            && self.font_size.is_none()
            && self.opacity.is_none()
            && self.points.is_none()
    }

    pub fn merge_from(&mut self, patch: &AnnotationStyle) {
        if patch.shape_type.is_some() {
            self.shape_type.clone_from(&patch.shape_type);
        }
        if patch.stroke_color.is_some() {
            self.stroke_color.clone_from(&patch.stroke_color);
        }
        if patch.fill_color.is_some() {
            self.fill_color.clone_from(&patch.fill_color);
        }
        if patch.stroke_width.is_some() {
            self.stroke_width = patch.stroke_width;
        }
        if patch.font_size.is_some() {
            self.font_size = patch.font_size;
        }
        if patch.opacity.is_some() {
            self.opacity = patch.opacity;
        }
        if patch.points.is_some() {
            self.points.clone_from(&patch.points);
        }
    }
}

/// Canonical active annotation record stored inside `annotations.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnnotationRecord {
    pub ann_id: String,
    pub paper_id: String,
    pub page: u32,
    #[serde(default)]
    pub kind: AnnotationKind,
    #[serde(default)]
    pub color: AnnotationColor,
    #[serde(default)]
    pub intent: AnnotationIntent,
    #[serde(default)]
    pub author: AnnotationAuthor,
    #[serde(default)]
    pub lens: String,
    #[serde(default = "default_manual_tier")]
    pub grounding_tier: String,
    #[serde(default)]
    pub exact_text: String,
    #[serde(default)]
    pub comment: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub rects: Vec<[f64; 4]>,
    #[serde(default)]
    pub style: AnnotationStyle,
    #[serde(default)]
    pub section_path: String,
    #[serde(default)]
    pub block_id: String,
    #[serde(default)]
    pub figure_id: String,
    #[serde(default)]
    pub crop_asset_rel: String,
    #[serde(default)]
    pub embed_wikilink: String,
    #[serde(default)]
    pub pdf_sha256: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance_status: Option<ProvenanceStatus>,
}

fn default_manual_tier() -> String {
    "manual".to_owned()
}

impl AnnotationRecord {
    /// Validate page, rects, and style, clamping rects to `[0..1]` and sorting coordinates.
    pub fn validate_and_normalize(&mut self) -> Result<(), AnnotationError> {
        if self.page < 1 {
            return Err(AnnotationError::InvalidPage(self.page));
        }
        if self.rects.is_empty() {
            return Err(AnnotationError::EmptyRects);
        }
        self.rects = normalize_rects(&self.rects)?;
        self.style = self.style.validate_and_normalize()?;
        if self.ann_id.trim().is_empty() {
            self.ann_id = generate_ann_id();
        }
        if self.created_at.is_empty() {
            self.created_at = utcnow_iso();
        }
        if self.updated_at.is_empty() {
            self.updated_at = self.created_at.clone();
        }
        Ok(())
    }

    /// Compute live provenance status against a PDF SHA-256 hex digest.
    pub fn with_live_provenance(mut self, current_pdf_sha256: &str) -> Self {
        self.provenance_status = Some(
            if current_pdf_sha256.is_empty() || self.pdf_sha256.is_empty() {
                ProvenanceStatus::Unknown
            } else if self.pdf_sha256 == current_pdf_sha256 {
                ProvenanceStatus::Verified
            } else {
                ProvenanceStatus::Changed
            },
        );
        self
    }

    /// Convert to a shared `paperforge_protocol::GroundingAnchor`.
    pub fn to_protocol_anchor(&self) -> GroundingAnchor {
        let mut metadata = Map::new();
        metadata.insert("kind".into(), Value::String(self.kind.as_str().into()));
        metadata.insert("color".into(), Value::String(self.color.as_str().into()));
        metadata.insert("intent".into(), Value::String(self.intent.as_str().into()));
        metadata.insert("author".into(), Value::String(self.author.as_str().into()));
        if !self.section_path.is_empty() {
            metadata.insert(
                "section_path".into(),
                Value::String(self.section_path.clone()),
            );
        }
        if !self.figure_id.is_empty() {
            metadata.insert("figure_id".into(), Value::String(self.figure_id.clone()));
        }
        if !self.comment.is_empty() {
            metadata.insert("comment".into(), Value::String(self.comment.clone()));
        }
        if !self.crop_asset_rel.is_empty() {
            metadata.insert(
                "crop_asset_rel".into(),
                Value::String(self.crop_asset_rel.clone()),
            );
        }
        if !self.embed_wikilink.is_empty() {
            metadata.insert(
                "embed_wikilink".into(),
                Value::String(self.embed_wikilink.clone()),
            );
        }
        GroundingAnchor {
            anchor_id: self.ann_id.clone(),
            doc_id: self.paper_id.clone(),
            page: self.page,
            block_id: if self.block_id.is_empty() {
                None
            } else {
                Some(self.block_id.clone())
            },
            bbox: self.rects.first().copied(),
            quote: self.exact_text.clone(),
            confidence: None,
            method: Some(self.grounding_tier.clone()),
            metadata,
        }
    }
}

/// Partial update patch carried by `op = "update"` events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct AnnotationPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<AnnotationColor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<AnnotationIntent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rects: Option<Vec<[f64; 4]>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<AnnotationStyle>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Append-only event written to `annotations.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum AnnotationEvent {
    Add {
        ann_id: String,
        record: Box<AnnotationRecord>,
    },
    Update {
        ann_id: String,
        patch: Box<AnnotationPatch>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        updated_at: Option<String>,
    },
    Delete {
        ann_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        updated_at: Option<String>,
    },
}

/// Result of scanning an `annotations.jsonl` file while tolerating corrupt lines.
#[derive(Debug, Clone, Default)]
pub struct ScanResult {
    pub events: Vec<(usize, Value)>,
    pub corrupt_lines: Vec<usize>,
}

/// Clamp and normalize one `[x0, y0, x1, y1]` rect to `[0.0, 1.0]` rounded to 5 decimals.
pub fn normalize_rect(raw: [f64; 4]) -> Result<[f64; 4], AnnotationError> {
    if !raw.iter().all(|v| v.is_finite()) {
        return Err(AnnotationError::InvalidRect(
            "coordinates must be finite".into(),
        ));
    }
    let mut x0 = raw[0].clamp(0.0, 1.0);
    let mut y0 = raw[1].clamp(0.0, 1.0);
    let mut x1 = raw[2].clamp(0.0, 1.0);
    let mut y1 = raw[3].clamp(0.0, 1.0);
    if x1 < x0 {
        std::mem::swap(&mut x0, &mut x1);
    }
    if y1 < y0 {
        std::mem::swap(&mut y0, &mut y1);
    }
    Ok([
        round_decimals(x0, 5),
        round_decimals(y0, 5),
        round_decimals(x1, 5),
        round_decimals(y1, 5),
    ])
}

/// Normalize a slice of rects.
pub fn normalize_rects(rects: &[[f64; 4]]) -> Result<Vec<[f64; 4]>, AnnotationError> {
    rects.iter().map(|&r| normalize_rect(r)).collect()
}

/// Scan raw JSONL bytes line-by-line, skipping undecodable/corrupt/non-object lines safely.
pub fn scan_jsonl_bytes(bytes: &[u8]) -> ScanResult {
    let mut result = ScanResult::default();
    for (idx, line_bytes) in bytes.split(|&b| b == b'\n').enumerate() {
        let lineno = idx + 1;
        let trimmed = strip_cr_whitespace(line_bytes);
        if trimmed.is_empty() {
            continue;
        }
        let Ok(line_str) = std::str::from_utf8(trimmed) else {
            result.corrupt_lines.push(lineno);
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(line_str) else {
            result.corrupt_lines.push(lineno);
            continue;
        };
        if !val.is_object() {
            result.corrupt_lines.push(lineno);
            continue;
        }
        result.events.push((lineno, val));
    }
    result
}

/// Scan an `annotations.jsonl` file on disk, returning empty result if it does not exist.
pub fn scan_jsonl_file(path: &Path) -> Result<ScanResult, AnnotationError> {
    if !path.exists() {
        return Ok(ScanResult::default());
    }
    let bytes = fs::read(path)?;
    Ok(scan_jsonl_bytes(&bytes))
}

/// Replay JSONL event objects (`add`/`update`/`delete`) into active annotations by `ann_id`.
///
/// Tolerates legacy records without an explicit `op` field (defaults to `"add"`),
/// and ignores malformed individual events without discarding valid entries.
pub fn replay_jsonl_bytes(bytes: &[u8]) -> (HashMap<String, AnnotationRecord>, Vec<usize>) {
    let scanned = scan_jsonl_bytes(bytes);
    let mut corrupt = scanned.corrupt_lines;
    let mut state: HashMap<String, AnnotationRecord> = HashMap::new();

    for (lineno, val) in scanned.events {
        let Some(obj) = val.as_object() else {
            corrupt.push(lineno);
            continue;
        };
        let op = obj.get("op").and_then(Value::as_str).unwrap_or("add");
        let ann_id = obj
            .get("ann_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if ann_id.is_empty() {
            corrupt.push(lineno);
            continue;
        }

        match op {
            "add" => {
                let mut rec_val = obj.get("record").cloned().unwrap_or_else(|| val.clone());
                if let Some(rec_obj) = rec_val.as_object_mut() {
                    rec_obj.remove("op");
                    rec_obj
                        .entry("ann_id".to_owned())
                        .or_insert_with(|| Value::String(ann_id.to_owned()));
                }
                match serde_json::from_value::<AnnotationRecord>(rec_val) {
                    Ok(rec) => {
                        state.insert(ann_id.to_owned(), rec);
                    }
                    Err(_) => {
                        corrupt.push(lineno);
                    }
                }
            }
            "update" => {
                if let Some(existing) = state.get_mut(ann_id) {
                    if let Some(patch_val) = obj.get("patch") {
                        if let Ok(patch) =
                            serde_json::from_value::<AnnotationPatch>(patch_val.clone())
                        {
                            if let Some(c) = patch.color {
                                existing.color = c;
                            }
                            if let Some(i) = patch.intent {
                                existing.intent = i;
                            }
                            if let Some(comment) = patch.comment {
                                existing.comment = comment;
                            }
                            if let Some(tags) = patch.tags {
                                existing.tags = tags;
                            }
                            if let Some(rects) = patch.rects {
                                if let Ok(norm) = normalize_rects(&rects) {
                                    if !norm.is_empty() {
                                        existing.rects = norm;
                                    }
                                }
                            }
                            if let Some(style_patch) = patch.style {
                                if let Ok(norm) = style_patch.validate_and_normalize() {
                                    existing.style.merge_from(&norm);
                                }
                            }
                        }
                    }
                    if let Some(ts) = obj.get("updated_at").and_then(Value::as_str) {
                        existing.updated_at = ts.to_owned();
                    }
                }
            }
            "delete" => {
                state.remove(ann_id);
            }
            _ => {
                corrupt.push(lineno);
            }
        }
    }

    (state, corrupt)
}

/// Load and replay active annotations from `path`, sorted identically to Python
/// `(page, rects[0][1], rects[0][0], created_at)`.
pub fn load_active_annotations(path: &Path) -> Result<Vec<AnnotationRecord>, AnnotationError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let bytes = fs::read(path)?;
    let (state, _corrupt) = replay_jsonl_bytes(&bytes);
    Ok(sort_annotations(state.into_values().collect()))
}

/// Load active annotations and also return the 1-based line numbers of skipped corrupt lines.
pub fn load_active_annotations_with_diagnostics(
    path: &Path,
) -> Result<(Vec<AnnotationRecord>, Vec<usize>), AnnotationError> {
    if !path.exists() {
        return Ok((Vec::new(), Vec::new()));
    }
    let bytes = fs::read(path)?;
    let (state, corrupt) = replay_jsonl_bytes(&bytes);
    Ok((sort_annotations(state.into_values().collect()), corrupt))
}

/// Build a shared `paperforge_protocol::AnnotationSidecar` from active annotations on disk.
pub fn load_protocol_sidecar(
    path: &Path,
    doc_id: impl Into<String>,
    source_hash: Option<String>,
) -> Result<AnnotationSidecar, AnnotationError> {
    let records = load_active_annotations(path)?;
    let anchors = records
        .iter()
        .map(AnnotationRecord::to_protocol_anchor)
        .collect();
    Ok(AnnotationSidecar {
        doc_id: doc_id.into(),
        source_hash,
        anchors,
        ..AnnotationSidecar::default()
    })
}

/// Sort active annotations in reading order `(page, y0, x0, created_at, ann_id)`.
pub fn sort_annotations(mut anns: Vec<AnnotationRecord>) -> Vec<AnnotationRecord> {
    anns.sort_by(|a, b| {
        let ra = a.rects.first().copied().unwrap_or([0.0; 4]);
        let rb = b.rects.first().copied().unwrap_or([0.0; 4]);
        a.page
            .cmp(&b.page)
            .then_with(|| ra[1].total_cmp(&rb[1]))
            .then_with(|| ra[0].total_cmp(&rb[0]))
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| a.ann_id.cmp(&b.ann_id))
    });
    anns
}

/// Append events to `annotations.jsonl`, inserting a leading newline if the file had a
/// partial tail without a trailing newline, and calling `sync_all()` before returning.
pub fn append_events(path: &Path, events: &[AnnotationEvent]) -> Result<(), AnnotationError> {
    if events.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let mut needs_newline = false;
    if path.exists() {
        let meta = fs::metadata(path)?;
        if meta.len() > 0 {
            let mut rf = File::open(path)?;
            rf.seek(SeekFrom::End(-1))?;
            let mut last = [0u8; 1];
            rf.read_exact(&mut last)?;
            if last[0] != b'\n' && last[0] != b'\r' {
                needs_newline = true;
            }
        }
    }

    let mut buf = String::new();
    if needs_newline {
        buf.push('\n');
    }
    for ev in events {
        buf.push_str(&serde_json::to_string(ev)?);
        buf.push('\n');
    }

    let mut fh = OpenOptions::new().create(true).append(true).open(path)?;
    fh.write_all(buf.as_bytes())?;
    fh.flush()?;
    fh.sync_all()?;
    Ok(())
}

/// Compute the monotonic sidecar revision from raw JSONL bytes.
///
/// Counts non-empty lines (both valid and corrupt) so every appended event
/// advances the revision by exactly `1` without requiring any header line in
/// existing `annotations.jsonl` files.
pub fn sidecar_revision_bytes(bytes: &[u8]) -> u64 {
    bytes
        .split(|&b| b == b'\n')
        .filter(|line| !strip_cr_whitespace(line).is_empty())
        .count() as u64
}

/// Return the current monotonic revision of `path` (`0` if the file does not exist).
pub fn sidecar_revision(path: &Path) -> Result<u64, AnnotationError> {
    if !path.exists() {
        return Ok(0);
    }
    let bytes = fs::read(path)?;
    Ok(sidecar_revision_bytes(&bytes))
}

/// Append events with an optional optimistic concurrency check on the sidecar revision.
///
/// When `expected_rev` is `Some(rev)` and does not match the current on-disk revision,
/// returns [`AnnotationError::RevisionConflict`] without modifying the file.
/// On success, returns the new revision after appending.
pub fn append_events_checked(
    path: &Path,
    events: &[AnnotationEvent],
    expected_rev: Option<u64>,
) -> Result<u64, AnnotationError> {
    let actual_rev = sidecar_revision(path)?;
    if let Some(expected) = expected_rev {
        if expected != actual_rev {
            return Err(AnnotationError::RevisionConflict {
                expected,
                actual: actual_rev,
            });
        }
    }
    if events.is_empty() {
        return Ok(actual_rev);
    }
    append_events(path, events)?;
    Ok(actual_rev + events.len() as u64)
}

/// Append a single annotation event with an optional optimistic `expected_rev` guard.
///
/// Preserves [`append_events`] unchanged for existing callers while allowing MCP/agent
/// writers to detect concurrent mutations cleanly.
pub fn append_annotation_checked(
    path: &Path,
    event: &AnnotationEvent,
    expected_rev: Option<u64>,
) -> Result<u64, AnnotationError> {
    append_events_checked(path, std::slice::from_ref(event), expected_rev)
}

/// Atomically compact a tombstoned `annotations.jsonl` when line count >= `COMPACT_MIN_LINES`
/// and exceeds `2 * active.len()`. Skips compaction if corrupt lines exist so evidence is never
/// silently discarded.
pub fn compact_jsonl_if_needed(path: &Path) -> Result<bool, AnnotationError> {
    if !path.exists() {
        return Ok(false);
    }
    let bytes = fs::read(path)?;
    let scanned = scan_jsonl_bytes(&bytes);
    let total_lines = scanned.events.len() + scanned.corrupt_lines.len();
    if !scanned.corrupt_lines.is_empty() && total_lines >= COMPACT_MIN_LINES {
        return Ok(false);
    }
    let (state, _corrupt) = replay_jsonl_bytes(&bytes);
    if total_lines < COMPACT_MIN_LINES || total_lines <= 2 * state.len() {
        return Ok(false);
    }
    let mut ordered: Vec<AnnotationRecord> = state.into_values().collect();
    ordered.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.ann_id.cmp(&b.ann_id))
    });

    let mut payload = String::with_capacity(ordered.len() * 256);
    for rec in ordered {
        if rec.ann_id.is_empty() {
            continue;
        }
        let ev = AnnotationEvent::Add {
            ann_id: rec.ann_id.clone(),
            record: Box::new(rec),
        };
        payload.push_str(&serde_json::to_string(&ev)?);
        payload.push('\n');
    }

    atomic_write_file(path, payload.as_bytes())?;
    Ok(true)
}

/// Atomically write `bytes` to `path` via a sibling temp file + `sync_all` + `rename`.
pub fn atomic_write_file(path: &Path, bytes: &[u8]) -> Result<(), AnnotationError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let seq = ANN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_name = format!(
        ".{}.tmp.{pid}.{seq}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("annotations.jsonl")
    );
    let tmp_path = parent.join(tmp_name);
    let write_res = (|| -> Result<(), AnnotationError> {
        let mut fh = File::create(&tmp_path)?;
        fh.write_all(bytes)?;
        fh.flush()?;
        fh.sync_all()?;
        drop(fh);
        // On Windows `rename` fails if destination exists; handle gracefully via fallback remove+rename.
        #[cfg(windows)]
        {
            if fs::rename(&tmp_path, path).is_err() {
                if path.exists() {
                    let _ = fs::remove_file(path);
                }
                fs::rename(&tmp_path, path)?;
            }
        }
        #[cfg(not(windows))]
        {
            fs::rename(&tmp_path, path)?;
        }
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// Generate a unique sidecar annotation ID (`ann_<12 hex chars>`).
pub fn generate_ann_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let seq = ANN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u64;
    // SplitMix64 mixer for compact well-distributed 48-bit hex suffix.
    let mut z = nanos ^ seq.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ pid.rotate_left(17);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    format!("ann_{:012x}", z & 0xffff_ffff_ffff)
}

/// Current UTC timestamp formatted as RFC 3339 / ISO 8601 (`YYYY-MM-DDTHH:MM:SS.uuuuuu+00:00`).
pub fn utcnow_iso() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs() as i64;
    let micros = dur.subsec_micros();
    let days = total_secs.div_euclid(86_400);
    let sod = total_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = sod / 3600;
    let min = (sod % 3600) / 60;
    let sec = sod % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{micros:06}+00:00")
}

/// Howard Hinnant's `civil_from_days`: converts Unix epoch days to `(year, month, day)`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

fn strip_cr_whitespace(bytes: &[u8]) -> &[u8] {
    let mut start = 0;
    let mut end = bytes.len();
    while start < end && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    &bytes[start..end]
}

#[inline]
fn round_decimals(value: f64, places: u32) -> f64 {
    let factor = 10f64.powi(places as i32);
    (value * factor).round() / factor
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_clamps_rects_and_styles() {
        let mut rec = AnnotationRecord {
            ann_id: String::new(),
            paper_id: "ABCD1234".into(),
            page: 2,
            kind: AnnotationKind::Area,
            color: AnnotationColor::Purple,
            intent: AnnotationIntent::Evidence,
            author: AnnotationAuthor::Agent,
            lens: "skeleton".into(),
            grounding_tier: "exact_object".into(),
            exact_text: "Figure 1".into(),
            comment: "Key cohort".into(),
            tags: vec!["cohort".into()],
            rects: vec![[1.2, 0.8, -0.1, 0.2]],
            style: AnnotationStyle {
                shape_type: Some("Rect".into()),
                stroke_width: Some(99.0),
                font_size: Some(4),
                opacity: Some(0.0),
                points: Some(vec![[-0.2, 1.5], [0.5, 0.5]]),
                ..AnnotationStyle::default()
            },
            section_path: "Results".into(),
            block_id: "p2_b3".into(),
            figure_id: "figure_1".into(),
            crop_asset_rel: "papers/ABCD1234/assets/ABCD1234_ann_1.jpg".into(),
            embed_wikilink: "![[ABCD1234_ann_1.jpg]]".into(),
            pdf_sha256: "abc123".into(),
            created_at: String::new(),
            updated_at: String::new(),
            batch_id: None,
            provenance_status: None,
        };
        rec.validate_and_normalize().unwrap();
        assert!(rec.ann_id.starts_with("ann_"));
        assert_eq!(rec.rects, vec![[0.0, 0.2, 1.0, 0.8]]);
        assert_eq!(rec.style.shape_type.as_deref(), Some("rect"));
        assert_eq!(rec.style.stroke_width, Some(16.0));
        assert_eq!(rec.style.font_size, Some(8));
        assert_eq!(rec.style.opacity, Some(0.05));
        assert_eq!(rec.style.points, Some(vec![[0.0, 1.0], [0.5, 0.5]]));

        rec.page = 0;
        assert!(matches!(
            rec.validate_and_normalize(),
            Err(AnnotationError::InvalidPage(0))
        ));
    }

    #[test]
    fn replay_tolerates_corrupt_lines_and_partial_tail() {
        let dir = std::env::temp_dir().join(format!("pf_ground_ann_test_{}", generate_ann_id()));
        let path = dir.join("annotations.jsonl");
        fs::create_dir_all(&dir).unwrap();

        let rec1 = AnnotationRecord {
            ann_id: "ann_000000000001".into(),
            paper_id: "KEY1".into(),
            page: 1,
            kind: AnnotationKind::Highlight,
            color: AnnotationColor::Yellow,
            intent: AnnotationIntent::Quote,
            author: AnnotationAuthor::User,
            lens: String::new(),
            grounding_tier: "exact_sentence".into(),
            exact_text: "Sensitivity was 94%.".into(),
            comment: "Primary result".into(),
            tags: vec![],
            rects: vec![[0.1, 0.2, 0.5, 0.22]],
            style: AnnotationStyle::default(),
            section_path: "Results".into(),
            block_id: "p1_b1".into(),
            figure_id: String::new(),
            crop_asset_rel: String::new(),
            embed_wikilink: String::new(),
            pdf_sha256: "sha1".into(),
            created_at: "2026-01-01T00:00:00+00:00".into(),
            updated_at: "2026-01-01T00:00:00+00:00".into(),
            batch_id: None,
            provenance_status: None,
        };
        let mut rec2 = rec1.clone();
        rec2.ann_id = "ann_000000000002".into();
        rec2.page = 2;

        // Write valid line + corrupt JSON + non-object + valid event WITHOUT trailing newline
        let mut raw = serde_json::to_string(&AnnotationEvent::Add {
            ann_id: rec1.ann_id.clone(),
            record: Box::new(rec1.clone()),
        })
        .unwrap();
        raw.push('\n');
        raw.push_str("{broken json line\n");
        raw.push_str("[1, 2, 3]\n");
        raw.push_str(
            &serde_json::to_string(&AnnotationEvent::Add {
                ann_id: rec2.ann_id.clone(),
                record: Box::new(rec2.clone()),
            })
            .unwrap(),
        );
        // Intentionally NO trailing newline
        fs::write(&path, raw.as_bytes()).unwrap();

        // Append update + delete; helper must insert leading newline automatically
        append_events(
            &path,
            &[
                AnnotationEvent::Update {
                    ann_id: rec1.ann_id.clone(),
                    patch: Box::new(AnnotationPatch {
                        color: Some(AnnotationColor::Green),
                        comment: Some("Verified!".into()),
                        ..AnnotationPatch::default()
                    }),
                    updated_at: Some("2026-01-02T00:00:00+00:00".into()),
                },
                AnnotationEvent::Delete {
                    ann_id: rec2.ann_id.clone(),
                    updated_at: Some("2026-01-02T00:00:00+00:00".into()),
                },
            ],
        )
        .unwrap();

        let (active, corrupt) = load_active_annotations_with_diagnostics(&path).unwrap();
        assert_eq!(corrupt, vec![2, 3]);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].ann_id, "ann_000000000001");
        assert_eq!(active[0].color, AnnotationColor::Green);
        assert_eq!(active[0].comment, "Verified!");
        assert_eq!(active[0].updated_at, "2026-01-02T00:00:00+00:00");

        let sidecar = load_protocol_sidecar(&path, "KEY1", Some("sha1".into())).unwrap();
        assert_eq!(sidecar.anchors.len(), 1);
        assert_eq!(sidecar.anchors[0].anchor_id, "ann_000000000001");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn show_pointer_validates_and_roundtrips_json() {
        let ptr = ShowPointer::new(3, vec![[1.2, 0.4, 0.1, 0.2]])
            .with_label("Figure 2A evidence")
            .with_ttl_ms(2500)
            .with_source("mcp:ground_quote")
            .validated()
            .unwrap();
        assert_eq!(ptr.page, 3);
        assert_eq!(ptr.rects, vec![[0.1, 0.2, 1.0, 0.4]]);
        assert_eq!(ptr.ttl_ms, 2500);

        let json = serde_json::to_string(&ptr).unwrap();
        let parsed: ShowPointer = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, ptr);

        // Minimal JSON omits optional fields and applies default ttl_ms.
        let minimal: ShowPointer =
            serde_json::from_str(r#"{"page":1,"rects":[[0.1,0.2,0.3,0.4]]}"#).unwrap();
        assert_eq!(minimal.ttl_ms, DEFAULT_POINTER_TTL_MS);
        assert_eq!(minimal.label, None);
        assert_eq!(minimal.source, None);

        // Validation catches page 0 and empty rects.
        assert!(matches!(
            ShowPointer::new(0, vec![[0.1, 0.2, 0.3, 0.4]]).validated(),
            Err(AnnotationError::InvalidPage(0))
        ));
        assert!(matches!(
            ShowPointer::new(1, vec![]).validated(),
            Err(AnnotationError::EmptyRects)
        ));
    }

    #[test]
    fn append_annotation_checked_detects_revision_conflicts() {
        let dir = std::env::temp_dir().join(format!("pf_ground_rev_test_{}", generate_ann_id()));
        let path = dir.join("annotations.jsonl");
        fs::create_dir_all(&dir).unwrap();

        let make_ev = |id: &str| AnnotationEvent::Add {
            ann_id: id.into(),
            record: Box::new(AnnotationRecord {
                ann_id: id.into(),
                paper_id: "REV1".into(),
                page: 1,
                kind: AnnotationKind::Highlight,
                color: AnnotationColor::Yellow,
                intent: AnnotationIntent::Evidence,
                author: AnnotationAuthor::Agent,
                lens: String::new(),
                grounding_tier: "exact_sentence".into(),
                exact_text: "Sample quote.".into(),
                comment: String::new(),
                tags: vec![],
                rects: vec![[0.1, 0.2, 0.5, 0.24]],
                style: AnnotationStyle::default(),
                section_path: String::new(),
                block_id: String::new(),
                figure_id: String::new(),
                crop_asset_rel: String::new(),
                embed_wikilink: String::new(),
                pdf_sha256: String::new(),
                created_at: "2026-01-01T00:00:00+00:00".into(),
                updated_at: "2026-01-01T00:00:00+00:00".into(),
                batch_id: None,
                provenance_status: None,
            }),
        };

        assert_eq!(sidecar_revision(&path).unwrap(), 0);

        // First write expecting rev 0 succeeds and advances to rev 1.
        let rev1 = append_annotation_checked(&path, &make_ev("ann_rev_1"), Some(0)).unwrap();
        assert_eq!(rev1, 1);
        assert_eq!(sidecar_revision(&path).unwrap(), 1);

        // Concurrent writer appends directly using legacy append_events -> rev is now 2.
        append_events(&path, &[make_ev("ann_rev_2")]).unwrap();
        assert_eq!(sidecar_revision(&path).unwrap(), 2);

        // Stale expected_rev=1 must fail with RevisionConflict without writing.
        let err = append_annotation_checked(&path, &make_ev("ann_rev_3"), Some(1)).unwrap_err();
        assert_eq!(
            err,
            AnnotationError::RevisionConflict {
                expected: 1,
                actual: 2
            }
        );
        assert_eq!(sidecar_revision(&path).unwrap(), 2);

        // Unchecked write (None) still succeeds and returns updated rev 3.
        let rev3 = append_annotation_checked(&path, &make_ev("ann_rev_3"), None).unwrap();
        assert_eq!(rev3, 3);

        let active = load_active_annotations(&path).unwrap();
        assert_eq!(active.len(), 3);

        let _ = fs::remove_dir_all(&dir);
    }
}
