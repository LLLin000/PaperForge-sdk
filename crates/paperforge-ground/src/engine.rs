//! 3-stage error-tolerant PDF & OCR-IR sentence and object grounding engine.
//!
//! Architecture (mirrors `paperforge/services/pdf_grounding.py` and
//! `paperforge/retrieval/grounding.py` without Python or quadratic `difflib`):
//! 1. **Stage 1 — Block coarse lock**: inverted token index + overlap/hint scoring.
//! 2. **Stage 2a — In-block fuzzy folded char-stream alignment**: O(N) exact fast path
//!    plus adaptive k-gram anchor + banded semi-global edit-distance alignment.
//! 3. **Stage 2b — Same-page cross-column / adjacent-block unique rescue**: recovers
//!    quotes split across adjacent blocks or columns on the same page.
//! 4. **Stage 3 — Honest left-margin bracket fallback**: for scanned/formula/low-alignment
//!    blocks, emits a left-margin bracket (`stage = "margin_fallback"`) carrying the
//!    exact block bbox and confidence score.

use crate::fold::{
    fold_text, fold_text_with_map, is_cjk_ideograph, parse_object_id, tokenize,
    tokenize_with_digits, ObjectKind, ParsedObjectId,
};
use paperforge_protocol::{DocumentBlock, DocumentIR, GroundingAnchor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::Path;

const NOISE_ROLES: &[&str] = &[
    "noise",
    "header",
    "footer",
    "page_number",
    "page_header",
    "page_footer",
    "watermark",
];

/// Error returned when loading grounding inputs or when a non-strict query cannot ground.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroundError {
    InvalidInput(String),
    NotFound(String),
    Io(String),
    Json(String),
}

impl fmt::Display for GroundError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::Io(msg) => write!(f, "I/O error: {msg}"),
            Self::Json(msg) => write!(f, "JSON error: {msg}"),
        }
    }
}

impl std::error::Error for GroundError {}

impl From<std::io::Error> for GroundError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

impl From<serde_json::Error> for GroundError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err.to_string())
    }
}

/// Optional per-character bbox inside a [`TextSpan`] or [`LineBox`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CharBox {
    #[serde(alias = "c")]
    pub text: String,
    #[serde(deserialize_with = "de_bbox")]
    pub bbox: [f64; 4],
}

/// Optional span- or line-level bounding box within a [`GroundBlock`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct LineBox {
    #[serde(default)]
    pub text: String,
    #[serde(deserialize_with = "de_bbox")]
    pub bbox: [f64; 4],
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chars: Vec<CharBox>,
}

/// Structured document block accepted from `blocks.structured.jsonl` or `DocumentIR`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct GroundBlock {
    #[serde(default, deserialize_with = "de_string_or_number")]
    pub block_id: String,
    #[serde(default = "default_page")]
    pub page: u32,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub text: String,
    #[serde(default, deserialize_with = "de_opt_bbox")]
    pub bbox: Option<[f64; 4]>,
    #[serde(default)]
    pub page_width: Option<f64>,
    #[serde(default)]
    pub page_height: Option<f64>,
    #[serde(default, deserialize_with = "de_section_path")]
    pub section_path: String,
    #[serde(default)]
    pub section_title: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<LineBox>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spans: Vec<LineBox>,
}

fn default_page() -> u32 {
    1
}

fn de_bbox<'de, D>(deserializer: D) -> Result<[f64; 4], D::Error>
where
    D: Deserializer<'de>,
{
    let val = Value::deserialize(deserializer)?;
    parse_bbox_value(&val)
        .ok_or_else(|| serde::de::Error::custom("expected bbox as [x0,y0,x1,y1] or {x0,y0,x1,y1}"))
}

fn de_opt_bbox<'de, D>(deserializer: D) -> Result<Option<[f64; 4]>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Value::deserialize(deserializer)?;
    if val.is_null() {
        return Ok(None);
    }
    parse_bbox_value(&val)
        .map(Some)
        .ok_or_else(|| serde::de::Error::custom("expected bbox as [x0,y0,x1,y1] or {x0,y0,x1,y1}"))
}

fn de_string_or_number<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Value::deserialize(deserializer)?;
    Ok(value_to_string(&val))
}

fn de_section_path<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Value::deserialize(deserializer)?;
    Ok(match val {
        Value::String(s) => s,
        Value::Array(items) => items
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join(" > "),
        _ => String::new(),
    })
}

fn value_to_string(val: &Value) -> String {
    match val {
        Value::String(s) => s.trim().to_owned(),
        Value::Number(n) => n.to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

impl GroundBlock {
    /// Convert a shared `paperforge_protocol::DocumentBlock` into a [`GroundBlock`].
    pub fn from_protocol_block(blk: &DocumentBlock, page_dims: Option<(f64, f64)>) -> Self {
        let (pw, ph) = page_dims.map_or((None, None), |(w, h)| (Some(w), Some(h)));
        let pw = blk
            .metadata
            .get("page_width")
            .and_then(Value::as_f64)
            .or(pw);
        let ph = blk
            .metadata
            .get("page_height")
            .and_then(Value::as_f64)
            .or(ph);
        let section_path = blk.section_path.join(" > ");
        Self {
            block_id: blk.block_id.clone(),
            page: blk.page.max(1),
            role: blk.role.clone(),
            text: blk.text.clone(),
            bbox: blk.bbox,
            page_width: pw,
            page_height: ph,
            section_path,
            section_title: String::new(),
            lines: Vec::new(),
            spans: Vec::new(),
        }
    }

    /// Canonical globally-unique block anchor ID (qualifies numeric IDs as `p<page>_b<id>`).
    pub fn canonical_anchor_id(&self) -> String {
        canonical_block_anchor_id(self.page, &self.block_id)
    }

    /// Effective section path (falls back to `section_title` if `section_path` is empty).
    pub fn effective_section(&self) -> &str {
        if !self.section_path.trim().is_empty() {
            self.section_path.trim()
        } else {
            self.section_title.trim()
        }
    }
}

/// Canonical anchor ID helper matching `_canonical_block_anchor_id` in `pdf_grounding.py`.
pub fn canonical_block_anchor_id(page: u32, block_id: &str) -> String {
    let raw = block_id.trim();
    if raw.is_empty() {
        return String::new();
    }
    if raw.bytes().all(|b| b.is_ascii_digit()) {
        format!("p{}_b{raw}", page.max(1))
    } else {
        raw.to_owned()
    }
}

/// Normalized entry loaded from `figure_inventory.json` or `table_inventory.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObjectEntry {
    pub id: String,
    pub kind: ObjectKind,
    pub page: u32,
    pub bbox: [f64; 4],
    #[serde(default)]
    pub page_width: Option<f64>,
    #[serde(default)]
    pub page_height: Option<f64>,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub caption_text: String,
    #[serde(default)]
    pub section_path: String,
    #[serde(default = "default_one")]
    pub confidence: f64,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub caption_block_id: String,
    #[serde(default)]
    pub asset_block_ids: Vec<String>,
    #[serde(default)]
    pub associated_text_block_ids: Vec<String>,
}

fn default_one() -> f64 {
    1.0
}

/// Grounding stage emitted in [`GroundResult`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroundStage {
    ExactSentence,
    ExactCrossColumn,
    ExactObject,
    ExactAnchorSentence,
    ExactAnchorBlock,
    MarginFallback,
    Unmatched,
    Ambiguous,
}

impl GroundStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ExactSentence => "exact_sentence",
            Self::ExactCrossColumn => "exact_cross_column",
            Self::ExactObject => "exact_object",
            Self::ExactAnchorSentence => "exact_anchor_sentence",
            Self::ExactAnchorBlock => "exact_anchor_block",
            Self::MarginFallback => "margin_fallback",
            Self::Unmatched => "unmatched",
            Self::Ambiguous => "ambiguous",
        }
    }
}

/// High-level grounding verification status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroundStatus {
    Exact,
    MarginFallback,
    Unmatched,
    Ambiguous,
}

impl GroundStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::MarginFallback => "margin_fallback",
            Self::Unmatched => "unmatched",
            Self::Ambiguous => "ambiguous",
        }
    }
}

/// Disambiguation candidate returned for `ambiguous` / `unmatched` strict checks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroundCandidate {
    pub page: u32,
    pub anchor_id: String,
    pub section_path: String,
    pub snippet: String,
}

/// Request options for [`GroundingIndex::ground`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GroundRequest {
    pub quote: String,
    pub figure_id: String,
    pub anchor_id: String,
    pub page_hint: Option<u32>,
    pub section_hint: String,
    pub strict_verify: bool,
}

impl GroundRequest {
    pub fn quote(text: impl Into<String>) -> Self {
        Self {
            quote: text.into(),
            ..Self::default()
        }
    }

    pub fn object(id: impl Into<String>) -> Self {
        Self {
            figure_id: id.into(),
            ..Self::default()
        }
    }

    pub fn anchor(id: impl Into<String>) -> Self {
        Self {
            anchor_id: id.into(),
            ..Self::default()
        }
    }

    pub fn with_page_hint(mut self, page: u32) -> Self {
        self.page_hint = Some(page);
        self
    }

    pub fn with_section_hint(mut self, section: impl Into<String>) -> Self {
        self.section_hint = section.into();
        self
    }

    pub fn with_strict_verify(mut self, strict: bool) -> Self {
        self.strict_verify = strict;
        self
    }
}

/// Output of the 3-stage grounding engine with normalized `[0..1]` rects.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroundResult {
    pub status: GroundStatus,
    pub stage: GroundStage,
    /// Backwards-compatible alias mirroring `stage` (matches `grounding_tier` in Python).
    pub grounding_tier: String,
    pub page: u32,
    /// Annotation geometry kind (`"highlight"`, `"area"`, or `"margin"`).
    pub kind: String,
    /// Clamped `[0..1]` normalized rects (one per line/column span, or margin bracket).
    pub rects: Vec<[f64; 4]>,
    /// Exact normalized `[0..1]` bounding box of the locked block/object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_bbox: Option<[f64; 4]>,
    pub matched_text: String,
    pub section_path: String,
    pub figure_id: String,
    pub anchor_id: String,
    pub confidence: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<GroundCandidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl GroundResult {
    /// Convert this grounding result into a shared `paperforge_protocol::GroundingAnchor`.
    pub fn to_protocol_anchor(
        &self,
        anchor_id: impl Into<String>,
        doc_id: impl Into<String>,
        quote: impl Into<String>,
    ) -> GroundingAnchor {
        let mut metadata = Map::new();
        metadata.insert("status".into(), Value::String(self.status.as_str().into()));
        metadata.insert("stage".into(), Value::String(self.stage.as_str().into()));
        metadata.insert("kind".into(), Value::String(self.kind.clone()));
        if !self.section_path.is_empty() {
            metadata.insert(
                "section_path".into(),
                Value::String(self.section_path.clone()),
            );
        }
        if !self.figure_id.is_empty() {
            metadata.insert("figure_id".into(), Value::String(self.figure_id.clone()));
        }
        if let Some(bb) = self.block_bbox {
            metadata.insert(
                "block_bbox".into(),
                Value::Array(bb.iter().map(|&v| Value::from(v)).collect()),
            );
        }
        if self.rects.len() > 1 {
            metadata.insert(
                "rects".into(),
                Value::Array(
                    self.rects
                        .iter()
                        .map(|r| Value::Array(r.iter().map(|&v| Value::from(v)).collect()))
                        .collect(),
                ),
            );
        }
        GroundingAnchor {
            anchor_id: anchor_id.into(),
            doc_id: doc_id.into(),
            page: self.page,
            block_id: if self.anchor_id.is_empty() {
                None
            } else {
                Some(self.anchor_id.clone())
            },
            bbox: self.rects.first().copied().or(self.block_bbox),
            quote: quote.into(),
            confidence: Some(self.confidence),
            method: Some(self.stage.as_str().to_owned()),
            metadata,
        }
    }
}

/// Retrieval hit descriptor matching `paperforge/retrieval/grounding.py`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct GroundingHit {
    #[serde(default)]
    pub paper_id: String,
    #[serde(default)]
    pub unit_id: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub object_kind: String,
    #[serde(default)]
    pub object_label: String,
    #[serde(default)]
    pub caption_text: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub page_span: Vec<u32>,
}

/// Resolved coordinate anchor for a retrieval hit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HitGrounding {
    pub status: String,
    pub grounding_tier: String,
    pub page: u32,
    pub rects: Vec<[f64; 4]>,
    pub source_block_ids: Vec<String>,
    pub anchor_id: String,
    pub confidence: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_asset_status: Option<String>,
}

// ---------------------------------------------------------------------------
// Internal precomputed index structures
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct IndexedLine {
    raw_char_start: u32,
    raw_char_end: u32,
    norm_bbox: [f64; 4],
    char_boxes: Vec<Option<[f64; 4]>>,
}

#[derive(Debug, Clone)]
struct IndexedBlock {
    block_id: String,
    canonical_anchor_id: String,
    page: u32,
    is_noise: bool,
    section_path: String,
    section_path_lower: String,
    norm_bbox: [f64; 4],
    raw_text: String,
    folded: String,
    folded_chars: Vec<char>,
    folded_is_ascii: bool,
    raw_map: Vec<u32>,
    tokens: Vec<String>,
    token_set: HashSet<String>,
    lines: Vec<IndexedLine>,
    has_explicit_lines: bool,
}

#[derive(Debug, Clone)]
struct IndexedObject {
    id: String,
    id_lower: String,
    label_lower: String,
    kind: ObjectKind,
    page: u32,
    norm_bbox: [f64; 4],
    caption_text: String,
    section_path: String,
    confidence: f64,
    status: String,
    caption_block_id: String,
    asset_block_ids: Vec<String>,
}

/// Reusable in-memory inverted-index grounding engine for one document.
///
/// Build once per paper (`GroundingIndex::build`), then call [`ground`](Self::ground)
/// or [`ground_object`](Self::ground_object) repeatedly in microseconds.
#[derive(Debug, Clone)]
pub struct GroundingIndex {
    blocks: Vec<IndexedBlock>,
    objects: Vec<IndexedObject>,
    /// Inverted token -> sorted block index postings.
    postings: HashMap<String, Vec<u32>>,
    /// Page number -> ordered block indices on that page.
    page_blocks: HashMap<u32, Vec<u32>>,
    /// `(page, block_id)` -> block index.
    block_by_key: HashMap<(u32, String), u32>,
    /// Canonical `(kind, number)` -> object indices.
    object_by_parsed: HashMap<(ObjectKind, String), Vec<u32>>,
}

impl GroundingIndex {
    /// Build a [`GroundingIndex`] from structured blocks and optional figure/table inventory entries.
    pub fn build(raw_blocks: Vec<GroundBlock>, raw_objects: Vec<ObjectEntry>) -> Self {
        let mut page_dims: HashMap<u32, (f64, f64)> = HashMap::new();
        for blk in &raw_blocks {
            if let (Some(w), Some(h)) = (blk.page_width, blk.page_height) {
                if w > 0.0 && h > 0.0 {
                    page_dims.entry(blk.page.max(1)).or_insert((w, h));
                }
            }
        }

        let mut blocks = Vec::with_capacity(raw_blocks.len());
        let mut postings: HashMap<String, Vec<u32>> = HashMap::new();
        let mut page_blocks: HashMap<u32, Vec<u32>> = HashMap::new();
        let mut block_by_key: HashMap<(u32, String), u32> = HashMap::new();

        for blk in raw_blocks {
            if blk.text.trim().is_empty() {
                continue;
            }
            let Some(raw_bbox) = blk.bbox else {
                continue;
            };
            let page = blk.page.max(1);
            let dims = match (blk.page_width, blk.page_height) {
                (Some(w), Some(h)) if w > 0.0 && h > 0.0 => Some((w, h)),
                _ => page_dims.get(&page).copied(),
            };
            let Some(norm_bbox) = normalize_bbox(raw_bbox, dims) else {
                continue;
            };

            let (folded, raw_map) = fold_text_with_map(&blk.text);
            let folded_is_ascii = folded.is_ascii();
            let folded_chars: Vec<char> = folded.chars().collect();
            let mut tokens: Vec<String> = tokenize_with_digits(&blk.text).into_iter().collect();
            tokens.sort_unstable();
            let token_set: HashSet<String> = tokens.iter().cloned().collect();
            let role_low = blk.role.trim().to_ascii_lowercase();
            let is_noise = NOISE_ROLES.contains(&role_low.as_str());
            let section_path = blk.effective_section().to_owned();
            let section_path_lower = section_path.to_ascii_lowercase();
            let canonical_anchor_id = blk.canonical_anchor_id();

            let src_lines = if !blk.lines.is_empty() {
                &blk.lines
            } else {
                &blk.spans
            };
            let (lines, has_explicit_lines) =
                build_indexed_lines(&blk.text, norm_bbox, src_lines, dims);

            let idx = blocks.len() as u32;
            for tok in &tokens {
                postings.entry(tok.clone()).or_default().push(idx);
            }
            page_blocks.entry(page).or_default().push(idx);
            if !blk.block_id.trim().is_empty() {
                block_by_key.insert((page, blk.block_id.trim().to_owned()), idx);
            }

            blocks.push(IndexedBlock {
                block_id: blk.block_id.trim().to_owned(),
                canonical_anchor_id,
                page,
                is_noise,
                section_path,
                section_path_lower,
                norm_bbox,
                raw_text: blk.text,
                folded,
                folded_chars,
                folded_is_ascii,
                raw_map,
                tokens,
                token_set,
                lines,
                has_explicit_lines,
            });
        }

        let mut objects = Vec::with_capacity(raw_objects.len());
        let mut object_by_parsed: HashMap<(ObjectKind, String), Vec<u32>> = HashMap::new();
        for obj in raw_objects {
            let page = obj.page.max(1);
            let dims = match (obj.page_width, obj.page_height) {
                (Some(w), Some(h)) if w > 0.0 && h > 0.0 => Some((w, h)),
                _ => page_dims.get(&page).copied(),
            };
            let Some(norm_bbox) = normalize_bbox(obj.bbox, dims) else {
                continue;
            };
            let parsed_id = parse_object_id(&obj.id).or_else(|| parse_object_id(&obj.label));
            let obj_idx = objects.len() as u32;
            if let Some(ref p) = parsed_id {
                object_by_parsed
                    .entry((p.kind, p.number.clone()))
                    .or_default()
                    .push(obj_idx);
            }
            objects.push(IndexedObject {
                id_lower: obj.id.trim().to_ascii_lowercase().replace(' ', "_"),
                label_lower: obj.label.trim().to_ascii_lowercase().replace(' ', "_"),
                id: obj.id,
                kind: obj.kind,
                page,
                norm_bbox,
                caption_text: obj.caption_text,
                section_path: obj.section_path,
                confidence: obj.confidence,
                status: if obj.status.is_empty() {
                    "matched".to_owned()
                } else {
                    obj.status
                },
                caption_block_id: obj.caption_block_id,
                asset_block_ids: obj.asset_block_ids,
            });
        }

        Self {
            blocks,
            objects,
            postings,
            page_blocks,
            block_by_key,
            object_by_parsed,
        }
    }

    /// Build a [`GroundingIndex`] directly from a `paperforge_protocol::DocumentIR`.
    pub fn from_document_ir(doc: &DocumentIR) -> Self {
        let mut page_dims = None;
        if let (Some(w), Some(h)) = (
            doc.metadata.get("page_width").and_then(Value::as_f64),
            doc.metadata.get("page_height").and_then(Value::as_f64),
        ) {
            if w > 0.0 && h > 0.0 {
                page_dims = Some((w, h));
            }
        }
        let blocks = doc
            .blocks
            .iter()
            .map(|b| GroundBlock::from_protocol_block(b, page_dims))
            .collect();
        Self::build(blocks, Vec::new())
    }

    /// Number of indexed structural blocks.
    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    /// Number of indexed figure/table inventory objects.
    pub fn object_count(&self) -> usize {
        self.objects.len()
    }

    /// Ground a quote, anchor block ID, or figure/table ID through the 3-stage pipeline.
    pub fn ground(&self, req: &GroundRequest) -> Result<GroundResult, GroundError> {
        let clean_anchor = req.anchor_id.trim();
        let clean_quote = req.quote.trim();
        let clean_fig = req.figure_id.trim();

        if !clean_anchor.is_empty() {
            return self.resolve_anchor_target(
                clean_anchor,
                clean_quote,
                req.page_hint,
                req.section_hint.trim(),
                clean_fig,
                req.strict_verify,
            );
        }

        if !clean_fig.is_empty() && clean_quote.is_empty() {
            return self.ground_object(clean_fig, req.page_hint);
        }

        if clean_quote.is_empty() {
            return Err(GroundError::InvalidInput(
                "either quote, anchor_id, or figure_id must be provided".into(),
            ));
        }

        let q_fold = fold_text(clean_quote);
        let q_chars: Vec<char> = q_fold.chars().collect();
        let mut q_tokens: Vec<String> = tokenize_with_digits(clean_quote).into_iter().collect();
        q_tokens.sort_unstable();
        if q_chars.is_empty() || q_tokens.is_empty() {
            return Err(GroundError::InvalidInput(
                "quote does not contain matchable text".into(),
            ));
        }

        // Empty block index (e.g. pure scanned PDF without OCR)
        if self.blocks.is_empty() {
            if let Some(ph) = req.page_hint {
                return Ok(margin_fallback_result(
                    ph.max(1),
                    [0.015, 0.12, 0.025, 0.22],
                    None,
                    clean_quote,
                    req.section_hint.trim(),
                    clean_fig,
                    "",
                    0.2,
                ));
            }
            if req.strict_verify {
                return Ok(unmatched_result(
                    "Document has no extractable text or OCR blocks; pass page_hint or run OCR.",
                    Vec::new(),
                ));
            }
            return Err(GroundError::NotFound(
                "document has no extractable blocks; pass page_hint for margin fallback".into(),
            ));
        }

        // Strict duplicate check across exact blocks
        if req.strict_verify {
            let ambig =
                self.find_exact_block_candidates(&q_fold, req.page_hint, req.section_hint.trim());
            if !ambig.is_empty() {
                let count = ambig.len();
                return Ok(GroundResult {
                    status: GroundStatus::Ambiguous,
                    stage: GroundStage::Ambiguous,
                    grounding_tier: GroundStage::Ambiguous.as_str().to_owned(),
                    page: ambig[0].page,
                    kind: "highlight".to_owned(),
                    rects: Vec::new(),
                    block_bbox: None,
                    matched_text: String::new(),
                    section_path: String::new(),
                    figure_id: clean_fig.to_owned(),
                    anchor_id: String::new(),
                    confidence: 0.0,
                    candidates: ambig,
                    detail: Some(format!(
                        "Quote matches {count} distinct locations; pass anchor_id or page_hint to disambiguate."
                    )),
                });
            }
        }

        // ── Stage 1: Coarse block lock via inverted token index ──
        let lock =
            self.stage1_lock_block(&q_fold, &q_tokens, req.page_hint, req.section_hint.trim());

        let Some(lock) = lock else {
            return self.handle_stage1_miss(
                &q_fold,
                &q_chars,
                clean_quote,
                req.page_hint,
                req.section_hint.trim(),
                clean_fig,
                req.strict_verify,
            );
        };

        if lock.raw_score < 0.55 {
            if let Some(res) = self.rescue_on_page(
                &q_fold,
                &q_chars,
                clean_quote,
                req.page_hint,
                req.section_hint.trim(),
                clean_fig,
            ) {
                return Ok(res);
            }
            if let Some(ph) = req.page_hint {
                if !self.page_blocks.contains_key(&ph) {
                    return Ok(margin_fallback_result(
                        ph.max(1),
                        [0.015, 0.12, 0.025, 0.22],
                        None,
                        clean_quote,
                        req.section_hint.trim(),
                        clean_fig,
                        "",
                        0.2,
                    ));
                }
            }
            if req.strict_verify {
                return Ok(unmatched_result(
                    "Quote could not be verified deterministically in document blocks.",
                    Vec::new(),
                ));
            }
            return Err(GroundError::NotFound(
                "quote could not be grounded in source text".into(),
            ));
        }

        let primary_blk = &self.blocks[lock.first_idx];
        let page = primary_blk.page;
        let sec_path = if !primary_blk.section_path.is_empty() {
            primary_blk.section_path.clone()
        } else if let Some(second_idx) = lock.second_idx {
            self.blocks[second_idx].section_path.clone()
        } else {
            String::new()
        };
        let anchor_id = primary_blk.canonical_anchor_id.clone();

        // ── Stage 2a: In-block (or locked adjacent-pair) fuzzy folded alignment ──
        if let Some(second_idx) = lock.second_idx {
            let b1 = &self.blocks[lock.first_idx];
            let b2 = &self.blocks[second_idx];
            if let Some((rects, score, spans_both)) =
                align_pair_blocks(b1, b2, &q_fold, &q_chars, false, 0.72)
            {
                let dist_check = (b1.has_explicit_lines && b2.has_explicit_lines)
                    && rects_look_distorted(&rects, q_chars.len());
                if !dist_check {
                    let stage = if spans_both {
                        GroundStage::ExactCrossColumn
                    } else {
                        GroundStage::ExactSentence
                    };
                    let block_bbox = if spans_both {
                        union_bbox(b1.norm_bbox, b2.norm_bbox)
                    } else {
                        b1.norm_bbox
                    };
                    return Ok(GroundResult {
                        status: GroundStatus::Exact,
                        stage,
                        grounding_tier: stage.as_str().to_owned(),
                        page,
                        kind: "highlight".to_owned(),
                        rects,
                        block_bbox: Some(block_bbox),
                        matched_text: clean_quote.to_owned(),
                        section_path: sec_path,
                        figure_id: clean_fig.to_owned(),
                        anchor_id,
                        confidence: round3(score.min(1.0)),
                        candidates: Vec::new(),
                        detail: None,
                    });
                }
            }
        } else {
            // Try primary locked block first; if Stage 2a misses on a tie/boilerplate block,
            // probe up to 3 close Stage 1 runner-ups before Stage 2b/3.
            for cand_idx in std::iter::once(lock.first_idx).chain(lock.runner_ups.iter().copied()) {
                let cblk = &self.blocks[cand_idx];
                if let Some(aln) = align_folded_quote(
                    &cblk.folded,
                    &cblk.folded_chars,
                    cblk.folded_is_ascii,
                    &q_fold,
                    &q_chars,
                    false,
                    0.72,
                ) {
                    let rects = map_match_to_rects(cblk, aln.start, aln.end);
                    if !rects.is_empty()
                        && (!cblk.has_explicit_lines
                            || !rects_look_distorted(&rects, q_chars.len()))
                    {
                        return Ok(GroundResult {
                            status: GroundStatus::Exact,
                            stage: GroundStage::ExactSentence,
                            grounding_tier: GroundStage::ExactSentence.as_str().to_owned(),
                            page: cblk.page,
                            kind: "highlight".to_owned(),
                            rects,
                            block_bbox: Some(cblk.norm_bbox),
                            matched_text: clean_quote.to_owned(),
                            section_path: cblk.section_path.clone(),
                            figure_id: clean_fig.to_owned(),
                            anchor_id: cblk.canonical_anchor_id.clone(),
                            confidence: round3(aln.score.min(1.0)),
                            candidates: Vec::new(),
                            detail: None,
                        });
                    }
                }
            }
        }

        // ── Stage 2b: Same-page cross-column / adjacent-block unique rescue ──
        if let Some(res) = self.rescue_on_page(
            &q_fold,
            &q_chars,
            clean_quote,
            Some(page),
            &sec_path,
            clean_fig,
        ) {
            return Ok(res);
        }

        if req.strict_verify {
            return Ok(unmatched_result(
                "Quote could not align precisely on block character stream.",
                vec![make_candidate(primary_blk)],
            ));
        }

        // ── Stage 3: Honest left-margin bracket fallback ──
        let margin_rect = left_margin_bracket(primary_blk.norm_bbox);
        Ok(margin_fallback_result(
            page,
            margin_rect,
            Some(primary_blk.norm_bbox),
            clean_quote,
            &sec_path,
            clean_fig,
            &anchor_id,
            round3(lock.raw_score),
        ))
    }

    /// Ground a figure or table identifier (`Fig. 2a`, `figure_2`, `Table S1`, `tbl-3`, etc.).
    pub fn ground_object(
        &self,
        figure_id: &str,
        page_hint: Option<u32>,
    ) -> Result<GroundResult, GroundError> {
        let clean = figure_id.trim();
        if clean.is_empty() {
            return Err(GroundError::InvalidInput(
                "figure_id must not be empty".into(),
            ));
        }
        let target_norm = clean.to_ascii_lowercase().replace(' ', "_");
        let target_parsed = parse_object_id(clean);

        // 1. Direct lookup in figure/table inventories
        let mut best_obj: Option<(&IndexedObject, f64)> = None;
        if let Some(ref parsed) = target_parsed {
            if let Some(indices) = self
                .object_by_parsed
                .get(&(parsed.kind, parsed.number.clone()))
            {
                for &idx in indices {
                    let obj = &self.objects[idx as usize];
                    let exact_id = obj.id_lower == target_norm;
                    let mut score = if exact_id { 2.0 } else { 1.0 };
                    if page_hint == Some(obj.page) {
                        score += 0.25;
                    }
                    if best_obj.map_or(true, |(_, bs)| score > bs) {
                        best_obj = Some((obj, score));
                    }
                }
            }
        }
        if best_obj.is_none() {
            for obj in &self.objects {
                if obj.id_lower == target_norm
                    || (!obj.label_lower.is_empty() && obj.label_lower == target_norm)
                {
                    let score = 2.0
                        + if page_hint == Some(obj.page) {
                            0.25
                        } else {
                            0.0
                        };
                    if best_obj.map_or(true, |(_, bs)| score > bs) {
                        best_obj = Some((obj, score));
                    }
                }
            }
        }

        if let Some((obj, _)) = best_obj {
            return Ok(GroundResult {
                status: GroundStatus::Exact,
                stage: GroundStage::ExactObject,
                grounding_tier: GroundStage::ExactObject.as_str().to_owned(),
                page: obj.page,
                kind: "area".to_owned(),
                rects: vec![obj.norm_bbox],
                block_bbox: Some(obj.norm_bbox),
                matched_text: if !obj.caption_text.is_empty() {
                    obj.caption_text.clone()
                } else {
                    clean.to_owned()
                },
                section_path: obj.section_path.clone(),
                figure_id: if !obj.id.is_empty() {
                    obj.id.clone()
                } else {
                    clean.to_owned()
                },
                anchor_id: if !obj.id.is_empty() {
                    obj.id.clone()
                } else {
                    clean.to_owned()
                },
                confidence: round3(obj.confidence.clamp(0.0, 1.0)),
                candidates: Vec::new(),
                detail: None,
            });
        }

        // 2. Fallback: search document caption/text blocks for "Figure N" / "Table N"
        if let Some(ref parsed) = target_parsed {
            if let Some(res) = self.resolve_caption_block_object(clean, parsed, page_hint) {
                return Ok(res);
            }
        }

        Err(GroundError::NotFound(format!(
            "object {clean:?} not found in inventories or caption blocks"
        )))
    }

    /// Resolve an on-demand retrieval hit to normalized `[0..1]` block/object coordinates
    /// (mirrors `resolve_hit_grounding` in `paperforge/retrieval/grounding.py`).
    pub fn resolve_hit_grounding(&self, hit: &GroundingHit, query: &str) -> Option<HitGrounding> {
        let src = hit.source.trim().to_ascii_lowercase();
        let obj_kind = hit.object_kind.trim().to_ascii_lowercase();
        if src == "object" || obj_kind == "figure" || obj_kind == "table" {
            return self.resolve_hit_object(hit);
        }
        self.resolve_hit_body(hit, query)
    }

    // ── Private helpers ────────────────────────────────────────────────────

    fn resolve_anchor_target(
        &self,
        anchor_id: &str,
        clean_quote: &str,
        page_hint: Option<u32>,
        section_hint: &str,
        figure_id: &str,
        strict_verify: bool,
    ) -> Result<GroundResult, GroundError> {
        let aid_low = anchor_id.to_ascii_lowercase();
        let mut matched: Vec<usize> = self
            .blocks
            .iter()
            .enumerate()
            .filter(|(_, b)| {
                b.canonical_anchor_id.to_ascii_lowercase() == aid_low
                    || b.block_id.to_ascii_lowercase() == aid_low
            })
            .map(|(i, _)| i)
            .collect();

        if matched.len() > 1 {
            if let Some(ph) = page_hint {
                let hinted: Vec<usize> = matched
                    .iter()
                    .copied()
                    .filter(|&i| self.blocks[i].page == ph)
                    .collect();
                if !hinted.is_empty() {
                    matched = hinted;
                }
            }
        }
        if matched.len() > 1 && strict_verify {
            let candidates: Vec<GroundCandidate> = matched
                .iter()
                .take(5)
                .map(|&i| make_candidate(&self.blocks[i]))
                .collect();
            return Ok(GroundResult {
                status: GroundStatus::Ambiguous,
                stage: GroundStage::Ambiguous,
                grounding_tier: GroundStage::Ambiguous.as_str().to_owned(),
                page: candidates[0].page,
                kind: "highlight".to_owned(),
                rects: Vec::new(),
                block_bbox: None,
                matched_text: String::new(),
                section_path: String::new(),
                figure_id: figure_id.to_owned(),
                anchor_id: String::new(),
                confidence: 0.0,
                candidates,
                detail: Some(format!(
                    "Anchor ID {anchor_id:?} matched {} blocks; use page-qualified ID (e.g. p<N>_b<id>) or pass page_hint.",
                    matched.len()
                )),
            });
        }
        if matched.is_empty() {
            if parse_object_id(anchor_id).is_some() {
                return self.ground_object(anchor_id, page_hint);
            }
            if strict_verify {
                return Ok(unmatched_result(
                    &format!("Anchor ID {anchor_id:?} not found in document blocks."),
                    Vec::new(),
                ));
            }
            return Err(GroundError::NotFound(format!(
                "anchor ID {anchor_id:?} not found in document blocks"
            )));
        }

        let blk = &self.blocks[matched[0]];
        let sec_path = if !blk.section_path.is_empty() {
            blk.section_path.clone()
        } else {
            section_hint.to_owned()
        };
        let canonical_aid = if !blk.canonical_anchor_id.is_empty() {
            blk.canonical_anchor_id.clone()
        } else {
            anchor_id.to_owned()
        };

        if !clean_quote.is_empty() {
            let q_fold = fold_text(clean_quote);
            let q_chars: Vec<char> = q_fold.chars().collect();
            if !q_chars.is_empty() {
                if let Some(aln) = align_folded_quote(
                    &blk.folded,
                    &blk.folded_chars,
                    blk.folded_is_ascii,
                    &q_fold,
                    &q_chars,
                    false,
                    0.72,
                ) {
                    let rects = map_match_to_rects(blk, aln.start, aln.end);
                    if !rects.is_empty()
                        && (!blk.has_explicit_lines || !rects_look_distorted(&rects, q_chars.len()))
                    {
                        return Ok(GroundResult {
                            status: GroundStatus::Exact,
                            stage: GroundStage::ExactAnchorSentence,
                            grounding_tier: GroundStage::ExactAnchorSentence.as_str().to_owned(),
                            page: blk.page,
                            kind: "highlight".to_owned(),
                            rects,
                            block_bbox: Some(blk.norm_bbox),
                            matched_text: clean_quote.to_owned(),
                            section_path: sec_path,
                            figure_id: figure_id.to_owned(),
                            anchor_id: canonical_aid,
                            confidence: round3(aln.score.min(1.0)),
                            candidates: Vec::new(),
                            detail: None,
                        });
                    }
                }
                if strict_verify {
                    return Ok(unmatched_result(
                        &format!(
                            "Quote did not align inside anchor {canonical_aid:?} on page {}.",
                            blk.page
                        ),
                        vec![make_candidate(blk)],
                    ));
                }
            }
        }

        let rects: Vec<[f64; 4]> = if blk.has_explicit_lines && !blk.lines.is_empty() {
            blk.lines.iter().map(|l| l.norm_bbox).collect()
        } else {
            vec![blk.norm_bbox]
        };
        Ok(GroundResult {
            status: GroundStatus::Exact,
            stage: GroundStage::ExactAnchorBlock,
            grounding_tier: GroundStage::ExactAnchorBlock.as_str().to_owned(),
            page: blk.page,
            kind: "highlight".to_owned(),
            rects,
            block_bbox: Some(blk.norm_bbox),
            matched_text: if !clean_quote.is_empty() {
                clean_quote.to_owned()
            } else {
                compact_snippet(&blk.raw_text, 300)
            },
            section_path: sec_path,
            figure_id: figure_id.to_owned(),
            anchor_id: canonical_aid,
            confidence: 1.0,
            candidates: Vec::new(),
            detail: None,
        })
    }

    fn stage1_lock_block(
        &self,
        q_fold: &str,
        q_tokens: &[String],
        page_hint: Option<u32>,
        section_hint: &str,
    ) -> Option<Stage1Lock> {
        let sec_low = section_hint.to_ascii_lowercase();
        let q_tok_count = q_tokens.len().max(1) as f64;

        // Accumulate token overlap counts using the inverted index.
        let mut counts = vec![0u16; self.blocks.len()];
        let mut touched: Vec<u32> = Vec::with_capacity(64);
        for tok in q_tokens {
            if let Some(list) = self.postings.get(tok) {
                for &idx in list {
                    let c = &mut counts[idx as usize];
                    if *c == 0 {
                        touched.push(idx);
                    }
                    *c = c.saturating_add(1);
                }
            }
        }

        // If inverted index produced no token overlap, still check page-hinted blocks
        // (handles boundary-glued formulas or OCR word merges).
        if touched.is_empty() {
            if let Some(ph) = page_hint {
                if let Some(pblks) = self.page_blocks.get(&ph) {
                    touched.extend_from_slice(pblks);
                }
            }
            if touched.is_empty() && self.blocks.len() <= 64 {
                touched.extend(0..self.blocks.len() as u32);
            }
        }

        let mut best: Option<Stage1Lock> = None;
        let mut best_rank = -1.0f64;
        let mut best_raw = 0.0f64;
        let mut best_len = usize::MAX;
        let mut ranked_singles: Vec<(f64, usize)> = Vec::new();

        // Sort touched blocks by descending token overlap (with hint bonus) so exact
        // substring matches are checked on the best candidates first and short-circuit.
        let mut scored_touched: Vec<(u16, u8, u32)> = Vec::with_capacity(touched.len());
        let no_hints = page_hint.is_none() && sec_low.is_empty();
        for &idx_u32 in &touched {
            let idx = idx_u32 as usize;
            let blk = &self.blocks[idx];
            let hint_bonus = if page_hint == Some(blk.page) {
                2u8
            } else {
                0u8
            } + if !sec_low.is_empty() && blk.section_path_lower.contains(&sec_low)
            {
                1u8
            } else {
                0u8
            };
            scored_touched.push((counts[idx], hint_bonus, idx_u32));
        }
        scored_touched.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

        let max_exact_checks = if scored_touched.len() <= 64 {
            scored_touched.len()
        } else {
            32
        };
        let min_exact_ov = if scored_touched.len() <= 64 {
            1
        } else {
            (q_tokens.len() / 2).max(2)
        };
        let max_possible_rank = 1.0
            + if page_hint.is_some() { 0.12 } else { 0.0 }
            + if !sec_low.is_empty() { 0.06 } else { 0.0 };

        for (pos, &(ov_u16, hint_bonus, idx_u32)) in scored_touched.iter().enumerate() {
            let idx = idx_u32 as usize;
            let blk = &self.blocks[idx];
            let ov = ov_u16 as usize;
            let check_exact = (pos < max_exact_checks || hint_bonus > 0) && ov >= min_exact_ov;
            let has_exact = check_exact && blk.folded.contains(q_fold);
            let raw_score = if has_exact {
                1.0
            } else if ov > 0 {
                ov as f64 / q_tok_count
            } else {
                continue;
            };
            let mut rank = raw_score;
            if hint_bonus & 2 != 0 {
                rank += 0.12;
            }
            if hint_bonus & 1 != 0 {
                rank += 0.06;
            }
            if raw_score >= 0.45 {
                ranked_singles.push((rank, idx));
            }
            // Length-aware tie-breaker: prefer tighter block when ranks are virtually equal.
            let b_len = blk.folded_chars.len();
            let better =
                rank > best_rank + 1e-9 || ((rank - best_rank).abs() <= 1e-9 && b_len < best_len);
            if better {
                best_rank = rank;
                best_raw = raw_score;
                best_len = b_len;
                best = Some(Stage1Lock {
                    first_idx: idx,
                    second_idx: None,
                    raw_score,
                    runner_ups: Vec::new(),
                });
                // Short-circuit immediately when an exact hit attains the maximum possible rank.
                if has_exact && (no_hints || (rank - max_possible_rank).abs() <= 1e-9) {
                    return best;
                }
            } else if best_raw >= 1.0 && no_hints {
                break;
            }
        }

        if let Some(ref mut lock) = best {
            if best_raw < 1.0 && ranked_singles.len() > 1 {
                let threshold = best_rank - 0.12;
                ranked_singles.retain(|&(r, idx)| r >= threshold && idx != lock.first_idx);
                ranked_singles.sort_by(|a, b| b.0.total_cmp(&a.0));
                lock.runner_ups = ranked_singles
                    .into_iter()
                    .take(5)
                    .map(|(_, idx)| idx)
                    .collect();
            }
        }

        // Adjacent same-page block pair check when no single block contains exact q_fold.
        if best_raw < 1.0 && self.blocks.len() >= 2 {
            // Prioritize adjacent pairs touching the top-scoring blocks to stay O(candidates).
            let mut candidate_pairs: Vec<(u16, usize)> = Vec::new();
            let mut seen_pairs: HashSet<usize> = HashSet::new();
            for &(_, _, idx_u32) in scored_touched.iter().take(24) {
                let idx = idx_u32 as usize;
                for p in [idx, idx.saturating_sub(1)] {
                    if p + 1 >= self.blocks.len() || !seen_pairs.insert(p) {
                        continue;
                    }
                    if self.blocks[p].page != self.blocks[p + 1].page {
                        continue;
                    }
                    let combined = counts[p].saturating_add(counts[p + 1]);
                    candidate_pairs.push((combined, p));
                }
            }
            candidate_pairs.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));

            for &(_, idx) in candidate_pairs.iter().take(16) {
                let b1 = &self.blocks[idx];
                let b2 = &self.blocks[idx + 1];
                let t1_hit = counts[idx] > 0;
                let t2_hit = counts[idx + 1] > 0;
                let pair_raw = if t1_hit && t2_hit {
                    let mut union_hit = 0usize;
                    for qt in q_tokens {
                        if b1.token_set.contains(qt) || b2.token_set.contains(qt) {
                            union_hit += 1;
                        }
                    }
                    union_hit as f64 / q_tok_count
                } else {
                    0.0
                };

                let mut final_raw = pair_raw;
                if (pair_raw >= 0.5 || (t1_hit && t2_hit))
                    && pair_contains_folded(&b1.folded, &b2.folded, q_fold)
                {
                    final_raw = 1.0;
                }
                if final_raw <= 0.0 {
                    continue;
                }

                let mut pair_rank = final_raw;
                if page_hint == Some(b1.page) {
                    pair_rank += 0.12;
                }
                if !sec_low.is_empty()
                    && (b1.section_path_lower.contains(&sec_low)
                        || b2.section_path_lower.contains(&sec_low))
                {
                    pair_rank += 0.06;
                }

                if pair_rank > best_rank + 0.01
                    || (best_raw < 0.55 && final_raw >= 0.55 && pair_rank > best_rank)
                {
                    best_rank = pair_rank;
                    best_raw = final_raw;
                    best = Some(Stage1Lock {
                        first_idx: idx,
                        second_idx: Some(idx + 1),
                        raw_score: final_raw,
                        runner_ups: Vec::new(),
                    });
                }
            }
        }

        best
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_stage1_miss(
        &self,
        q_fold: &str,
        q_chars: &[char],
        clean_quote: &str,
        page_hint: Option<u32>,
        section_hint: &str,
        figure_id: &str,
        strict_verify: bool,
    ) -> Result<GroundResult, GroundError> {
        if let Some(res) = self.rescue_on_page(
            q_fold,
            q_chars,
            clean_quote,
            page_hint,
            section_hint,
            figure_id,
        ) {
            return Ok(res);
        }
        if let Some(ph) = page_hint {
            if !self.page_blocks.contains_key(&ph) {
                return Ok(margin_fallback_result(
                    ph.max(1),
                    [0.015, 0.12, 0.025, 0.22],
                    None,
                    clean_quote,
                    section_hint,
                    figure_id,
                    "",
                    0.2,
                ));
            }
        }
        if strict_verify {
            return Ok(unmatched_result(
                "Quote could not be verified deterministically in document blocks.",
                Vec::new(),
            ));
        }
        Err(GroundError::NotFound(
            "quote could not be grounded in source text".into(),
        ))
    }

    /// Stage 2b: unique same-page cross-column / adjacent-block rescue.
    fn rescue_on_page(
        &self,
        q_fold: &str,
        q_chars: &[char],
        clean_quote: &str,
        page_opt: Option<u32>,
        section_hint: &str,
        figure_id: &str,
    ) -> Option<GroundResult> {
        let page = page_opt?;
        let pblks = self.page_blocks.get(&page)?;
        if pblks.is_empty() {
            return None;
        }
        let min_cross = if q_chars.len() >= 35 {
            0.86
        } else if q_chars.len() >= 16 {
            0.92
        } else {
            1.0
        };

        // Build concatenated page folded stream with per-char (block_idx, local_folded_char_idx).
        let mut page_folded = String::new();
        let mut page_chars: Vec<char> = Vec::new();
        let mut page_owner: Vec<(u32, u32)> = Vec::new();
        for &bidx in pblks {
            let blk = &self.blocks[bidx as usize];
            page_folded.push_str(&blk.folded);
            for (ci, &ch) in blk.folded_chars.iter().enumerate() {
                page_chars.push(ch);
                page_owner.push((bidx, ci as u32));
            }
        }
        let page_ascii = page_folded.is_ascii();
        let aln = align_folded_quote(
            &page_folded,
            &page_chars,
            page_ascii,
            q_fold,
            q_chars,
            true,
            min_cross,
        )?;
        if aln.end <= aln.start || aln.end > page_owner.len() {
            return None;
        }

        // Split matched range cleanly by owning block so rects never bridge columns.
        let mut rects: Vec<[f64; 4]> = Vec::new();
        let mut combined_bbox: Option<[f64; 4]> = None;
        let mut primary_anchor = String::new();
        let mut primary_sec = section_hint.to_owned();
        let mut cursor = aln.start;
        while cursor < aln.end {
            let (bidx, local_start) = page_owner[cursor];
            let mut local_end = local_start + 1;
            let mut next = cursor + 1;
            while next < aln.end && page_owner[next].0 == bidx {
                local_end = page_owner[next].1 + 1;
                next += 1;
            }
            let blk = &self.blocks[bidx as usize];
            if primary_anchor.is_empty() {
                primary_anchor.clone_from(&blk.canonical_anchor_id);
                if !blk.section_path.is_empty() {
                    primary_sec.clone_from(&blk.section_path);
                }
            }
            combined_bbox = Some(match combined_bbox {
                Some(acc) => union_bbox(acc, blk.norm_bbox),
                None => blk.norm_bbox,
            });
            let mut blk_rects = map_match_to_rects(blk, local_start as usize, local_end as usize);
            if blk.has_explicit_lines && rects_look_distorted(&blk_rects, q_chars.len()) {
                return None;
            }
            rects.append(&mut blk_rects);
            cursor = next;
        }
        if rects.is_empty() {
            return None;
        }

        Some(GroundResult {
            status: GroundStatus::Exact,
            stage: GroundStage::ExactCrossColumn,
            grounding_tier: GroundStage::ExactCrossColumn.as_str().to_owned(),
            page,
            kind: "highlight".to_owned(),
            rects,
            block_bbox: combined_bbox,
            matched_text: clean_quote.to_owned(),
            section_path: primary_sec,
            figure_id: figure_id.to_owned(),
            anchor_id: primary_anchor,
            confidence: round3(aln.score.min(1.0)),
            candidates: Vec::new(),
            detail: None,
        })
    }

    fn find_exact_block_candidates(
        &self,
        q_fold: &str,
        page_hint: Option<u32>,
        section_hint: &str,
    ) -> Vec<GroundCandidate> {
        let mut hits: Vec<usize> = self
            .blocks
            .iter()
            .enumerate()
            .filter(|(_, b)| b.folded.contains(q_fold))
            .map(|(i, _)| i)
            .collect();
        if hits.len() <= 1 {
            return Vec::new();
        }
        if let Some(ph) = page_hint {
            let hinted: Vec<usize> = hits
                .iter()
                .copied()
                .filter(|&i| self.blocks[i].page == ph)
                .collect();
            if hinted.len() == 1 {
                return Vec::new();
            }
            if !hinted.is_empty() {
                hits = hinted;
            }
        }
        let sec_low = section_hint.to_ascii_lowercase();
        if !sec_low.is_empty() {
            let sec_hits: Vec<usize> = hits
                .iter()
                .copied()
                .filter(|&i| self.blocks[i].section_path_lower.contains(&sec_low))
                .collect();
            if sec_hits.len() == 1 {
                return Vec::new();
            }
            if !sec_hits.is_empty() {
                hits = sec_hits;
            }
        }
        hits.into_iter()
            .take(5)
            .map(|i| make_candidate(&self.blocks[i]))
            .collect()
    }

    fn resolve_caption_block_object(
        &self,
        raw_id: &str,
        parsed: &ParsedObjectId,
        page_hint: Option<u32>,
    ) -> Option<GroundResult> {
        let mut best: Option<(&IndexedBlock, f64)> = None;
        for blk in &self.blocks {
            if blk.is_noise {
                continue;
            }
            let tier_score = caption_match_tier(&blk.raw_text, parsed)?;
            let mut score = tier_score;
            if page_hint == Some(blk.page) {
                score += 0.25;
            }
            if best.map_or(true, |(_, bs)| score > bs) {
                best = Some((blk, score));
            }
        }
        let (blk, score) = best?;
        let conf = if score >= 2.0 { 0.9 } else { 0.75 };
        Some(GroundResult {
            status: GroundStatus::Exact,
            stage: GroundStage::ExactObject,
            grounding_tier: GroundStage::ExactObject.as_str().to_owned(),
            page: blk.page,
            kind: "area".to_owned(),
            rects: vec![blk.norm_bbox],
            block_bbox: Some(blk.norm_bbox),
            matched_text: compact_snippet(&blk.raw_text, 400),
            section_path: blk.section_path.clone(),
            figure_id: raw_id.to_owned(),
            anchor_id: if !blk.canonical_anchor_id.is_empty() {
                blk.canonical_anchor_id.clone()
            } else {
                raw_id.to_owned()
            },
            confidence: conf,
            candidates: Vec::new(),
            detail: None,
        })
    }

    fn resolve_hit_object(&self, hit: &GroundingHit) -> Option<HitGrounding> {
        let obj_kind = {
            let k = hit.object_kind.trim().to_ascii_lowercase();
            if k == "table"
                || (k != "figure"
                    && (hit.unit_id.to_ascii_lowercase().contains("table")
                        || hit.object_label.to_ascii_lowercase().starts_with("tab")))
            {
                ObjectKind::Table
            } else {
                ObjectKind::Figure
            }
        };
        let (page_hint, blk_hint) = parse_object_page_block(&hit.unit_id, &hit.object_label);
        let page_hint = page_hint.or_else(|| hit.page_span.first().copied().filter(|&p| p >= 1));
        let caption_text = if !hit.caption_text.is_empty() {
            &hit.caption_text
        } else {
            &hit.text
        };

        let mut best_obj: Option<(&IndexedObject, f64)> = None;
        for obj in &self.objects {
            if obj.kind != obj_kind {
                continue;
            }
            if let (Some(ph), Some(ref bh)) = (page_hint, &blk_hint) {
                if obj.page == ph
                    && (obj.caption_block_id == *bh || obj.asset_block_ids.iter().any(|x| x == bh))
                {
                    best_obj = Some((obj, 2.0));
                    break;
                }
            }
            let mut ov = caption_overlap(caption_text, &obj.caption_text);
            if page_hint == Some(obj.page) && ov >= 0.45 {
                ov += 0.3;
            }
            if ov >= 0.55 && best_obj.map_or(true, |(_, bs)| ov > bs) {
                best_obj = Some((obj, ov));
            }
        }

        if let Some((obj, _)) = best_obj {
            let mut block_ids = Vec::new();
            let mut rects = vec![obj.norm_bbox];
            for aid in &obj.asset_block_ids {
                block_ids.push(format!("p{}:{aid}", obj.page));
            }
            if !obj.caption_block_id.is_empty() {
                block_ids.push(format!("p{}:{}", obj.page, obj.caption_block_id));
                if let Some(&bidx) = self
                    .block_by_key
                    .get(&(obj.page, obj.caption_block_id.clone()))
                {
                    rects.push(self.blocks[bidx as usize].norm_bbox);
                }
            }
            dedup_rects(&mut rects);
            let anchor_id = block_ids
                .first()
                .cloned()
                .unwrap_or_else(|| format!("p{}:{}", obj.page, obj_kind.as_str()));
            return Some(HitGrounding {
                status: "resolved".to_owned(),
                grounding_tier: "exact".to_owned(),
                page: obj.page,
                rects,
                source_block_ids: block_ids,
                anchor_id,
                confidence: round3(obj.confidence.clamp(0.0, 1.0)),
                resolved_asset_status: Some(obj.status.clone()),
            });
        }

        // Direct block fallback when inventory did not match
        if let (Some(ph), Some(bh)) = (page_hint, blk_hint) {
            if let Some(&bidx) = self.block_by_key.get(&(ph, bh.clone())) {
                let blk = &self.blocks[bidx as usize];
                let aid = format!("p{ph}:{bh}");
                return Some(HitGrounding {
                    status: "resolved".to_owned(),
                    grounding_tier: "exact".to_owned(),
                    page: ph,
                    rects: vec![blk.norm_bbox],
                    source_block_ids: vec![aid.clone()],
                    anchor_id: aid,
                    confidence: 0.85,
                    resolved_asset_status: None,
                });
            }
        }
        None
    }

    fn resolve_hit_body(&self, hit: &GroundingHit, query: &str) -> Option<HitGrounding> {
        let unit_fold = fold_text(&hit.text);
        let unit_tokens = tokenize(&hit.text);
        if unit_tokens.is_empty() && unit_fold.chars().count() < 12 {
            return None;
        }
        let query_tokens = tokenize(query);

        let pages: Vec<u32> = if hit.page_span.len() >= 2 {
            let p0 = hit.page_span[0].max(1);
            let p1 = hit.page_span[1].max(1);
            let (lo, hi) = (p0.min(p1), p0.max(p1));
            (lo..=hi)
                .filter(|p| self.page_blocks.contains_key(p))
                .collect()
        } else {
            let mut ps: Vec<u32> = self.page_blocks.keys().copied().collect();
            ps.sort_unstable();
            ps
        };

        struct BodyHitCandidate<'a> {
            q_ov: f64,
            unit_align: f64,
            is_verbatim: bool,
            token_len: usize,
            page: u32,
            anchor_id: String,
            rect: [f64; 4],
            folded: &'a str,
        }
        let mut verified: Vec<BodyHitCandidate<'_>> = Vec::new();
        for p in pages {
            let Some(pblks) = self.page_blocks.get(&p) else {
                continue;
            };
            let has_non_noise = pblks.iter().any(|&i| !self.blocks[i as usize].is_noise);
            for &bidx in pblks {
                let blk = &self.blocks[bidx as usize];
                if has_non_noise && blk.is_noise {
                    continue;
                }
                let bfold = &blk.folded;
                let prefix_b: String = bfold.chars().take(80).collect();
                let prefix_u: String = unit_fold.chars().take(80).collect();
                let is_verbatim = bfold.chars().count() >= 24
                    && (unit_fold.contains(&prefix_b) || bfold.contains(&prefix_u));
                let unit_align = if is_verbatim {
                    1.0
                } else if blk.tokens.len() >= 2 && !unit_tokens.is_empty() {
                    let hit_cnt = blk
                        .tokens
                        .iter()
                        .filter(|t| unit_tokens.contains(*t))
                        .count();
                    hit_cnt as f64 / blk.tokens.len() as f64
                } else {
                    0.0
                };
                if unit_align < 0.45 {
                    continue;
                }
                let q_ov = if !query_tokens.is_empty() {
                    let q_cnt = blk
                        .tokens
                        .iter()
                        .filter(|t| query_tokens.contains(*t))
                        .count();
                    q_cnt as f64 / query_tokens.len() as f64
                } else {
                    0.0
                };
                let aid = if !blk.block_id.is_empty() {
                    format!("p{}:{}", blk.page, blk.block_id)
                } else {
                    format!("p{}:body", blk.page)
                };
                verified.push(BodyHitCandidate {
                    q_ov,
                    unit_align,
                    is_verbatim,
                    token_len: blk.tokens.len(),
                    page: blk.page,
                    anchor_id: aid,
                    rect: blk.norm_bbox,
                    folded: bfold.as_str(),
                });
            }
        }
        if verified.is_empty() {
            return None;
        }
        verified.sort_by(|a, b| {
            b.q_ov
                .total_cmp(&a.q_ov)
                .then_with(|| b.unit_align.total_cmp(&a.unit_align))
                .then_with(|| b.is_verbatim.cmp(&a.is_verbatim))
                .then_with(|| b.token_len.cmp(&a.token_len))
        });

        let best = &verified[0];
        let has_v_comp = verified[1..].iter().any(|it| {
            it.anchor_id != best.anchor_id
                && it.is_verbatim
                && (it.folded == best.folded || (it.q_ov - best.q_ov).abs() <= 0.10)
        });
        let has_c_comp = verified[1..].iter().any(|it| {
            it.anchor_id != best.anchor_id
                && (it.unit_align - best.unit_align).abs() <= 0.08
                && (it.q_ov - best.q_ov).abs() <= 0.10
        });
        let is_exact = (best.is_verbatim && !has_v_comp && !has_c_comp)
            || (best.unit_align >= 0.85 && !has_c_comp);

        let mut rects = vec![best.rect];
        let mut block_ids = vec![best.anchor_id.clone()];
        for it in &verified[1..] {
            if it.page != best.page || it.anchor_id == best.anchor_id {
                continue;
            }
            if !(best.q_ov > 0.0 && it.q_ov >= 0.5 * best.q_ov) {
                continue;
            }
            if is_exact && !(it.is_verbatim || it.unit_align >= 0.85) {
                continue;
            }
            rects.push(it.rect);
            block_ids.push(it.anchor_id.clone());
            break;
        }
        dedup_rects(&mut rects);
        let conf = round3((0.5 * best.unit_align + 0.5 * best.q_ov.max(best.unit_align)).min(1.0));
        let status = if is_exact { "resolved" } else { "candidate" };
        Some(HitGrounding {
            status: status.to_owned(),
            grounding_tier: if is_exact { "exact" } else { "candidate" }.to_owned(),
            page: best.page,
            rects,
            anchor_id: block_ids[0].clone(),
            source_block_ids: block_ids,
            confidence: conf,
            resolved_asset_status: None,
        })
    }
}

struct Stage1Lock {
    first_idx: usize,
    second_idx: Option<usize>,
    raw_score: f64,
    runner_ups: Vec<usize>,
}

#[derive(Debug, Clone, Copy)]
struct AlignmentMatch {
    /// Start index in `haystack_chars` (inclusive).
    start: usize,
    /// End index in `haystack_chars` (exclusive).
    end: usize,
    score: f64,
}

// ---------------------------------------------------------------------------
// Fast Stage 2a: Exact substring + adaptive k-gram anchor + banded semi-global DP
// ---------------------------------------------------------------------------

fn align_folded_quote(
    haystack_str: &str,
    haystack_chars: &[char],
    haystack_ascii: bool,
    q_str: &str,
    q_chars: &[char],
    require_unique: bool,
    min_fuzzy_score: f64,
) -> Option<AlignmentMatch> {
    if haystack_chars.is_empty() || q_chars.is_empty() {
        return None;
    }

    // 1. O(N) exact substring fast path
    if let Some(byte_pos) = haystack_str.find(q_str) {
        if require_unique {
            let next_byte = if haystack_ascii {
                byte_pos + 1
            } else {
                byte_pos
                    + haystack_str[byte_pos..]
                        .chars()
                        .next()
                        .map_or(1, char::len_utf8)
            };
            if next_byte < haystack_str.len() && haystack_str[next_byte..].contains(q_str) {
                return None;
            }
        }
        let char_start = if haystack_ascii {
            byte_pos
        } else {
            haystack_str[..byte_pos].chars().count()
        };
        let char_end = char_start + q_chars.len();
        return Some(AlignmentMatch {
            start: char_start,
            end: char_end.min(haystack_chars.len()),
            score: 1.0,
        });
    }

    if min_fuzzy_score > 1.0 {
        return None;
    }

    // 2. Adaptive k-gram anchor discovery + banded semi-global edit distance
    let q_len = q_chars.len();
    let h_len = haystack_chars.len();
    let k = if q_len >= 20 {
        5
    } else if q_len >= 8 {
        4
    } else {
        3
    };
    if q_len < k || h_len < k {
        return None;
    }

    let max_edits = ((1.0 - min_fuzzy_score) * q_len as f64).ceil() as usize + 2;
    let candidate_windows = find_anchor_windows(haystack_chars, q_chars, k, max_edits);

    let mut best: Option<AlignmentMatch> = None;
    for (w_start, w_end) in candidate_windows {
        let win = &haystack_chars[w_start..w_end];
        if let Some((rel_s, rel_e, dist)) = semi_global_edit_align(q_chars, win, max_edits) {
            let span_len = rel_e.saturating_sub(rel_s);
            if span_len == 0 {
                continue;
            }
            let max_span = ((q_len as f64) * 1.45) as usize;
            let max_span = max_span.max(q_len + 16);
            if span_len > max_span {
                continue;
            }
            let score = 1.0 - (dist as f64 / q_len.max(1) as f64);
            let matched_est = q_len.saturating_sub(dist) as f64;
            let density = matched_est / span_len.max(1) as f64;
            if score >= min_fuzzy_score && density >= 0.55 && best.map_or(true, |b| score > b.score)
            {
                best = Some(AlignmentMatch {
                    start: w_start + rel_s,
                    end: w_start + rel_e,
                    score: score.clamp(0.0, 1.0),
                });
            }
        }
    }

    let matched = best?;
    if require_unique {
        let seg_min = ((q_len * 7) / 10).max(4);
        let dup_thresh = 0.75f64.max(min_fuzzy_score * 0.92);
        let dup_max_edits = ((1.0 - dup_thresh) * q_len as f64).ceil() as usize + 1;
        for seg in [
            &haystack_chars[..matched.start],
            &haystack_chars[matched.end..],
        ] {
            if seg.len() >= seg_min {
                let wins = find_anchor_windows(seg, q_chars, k, dup_max_edits);
                for (ws, we) in wins {
                    if let Some((_rs, _re, dist)) =
                        semi_global_edit_align(q_chars, &seg[ws..we], dup_max_edits)
                    {
                        let s = 1.0 - (dist as f64 / q_len.max(1) as f64);
                        if s >= dup_thresh {
                            return None;
                        }
                    }
                }
            }
        }
    }

    Some(matched)
}

fn find_anchor_windows(
    haystack: &[char],
    needle: &[char],
    k: usize,
    max_edits: usize,
) -> Vec<(usize, usize)> {
    let n_len = needle.len();
    let h_len = haystack.len();
    if n_len < k || h_len < k {
        return Vec::new();
    }

    // Sample up to 16 evenly spaced k-grams from the needle.
    let max_pos = n_len - k;
    let num_anchors = (max_pos + 1).min(16);
    let mut anchors: Vec<(u64, usize)> = Vec::with_capacity(num_anchors);
    for a in 0..num_anchors {
        let pos = if num_anchors == 1 {
            0
        } else {
            (a * max_pos) / (num_anchors - 1)
        };
        anchors.push((hash_kgram(&needle[pos..pos + k]), pos));
    }

    // Collect diagonal votes where haystack k-gram matches an anchor hash.
    let mut diags: Vec<isize> = Vec::with_capacity(32);
    for h_pos in 0..=(h_len - k) {
        let hh = hash_kgram(&haystack[h_pos..h_pos + k]);
        for &(ah, n_pos) in &anchors {
            if hh == ah && haystack[h_pos..h_pos + k] == needle[n_pos..n_pos + k] {
                diags.push(h_pos as isize - n_pos as isize);
            }
        }
    }
    if diags.is_empty() {
        return Vec::new();
    }
    diags.sort_unstable();

    // Cluster nearby diagonals into windows; pick top 3 clusters by vote count.
    let tol = (max_edits.max(4)) as isize;
    let mut clusters: Vec<(usize, isize)> = Vec::new(); // (votes, center_diag)
    let mut i = 0;
    while i < diags.len() {
        let mut j = i + 1;
        while j < diags.len() && diags[j] - diags[j - 1] <= tol {
            j += 1;
        }
        let votes = j - i;
        let median_d = diags[i + votes / 2];
        clusters.push((votes, median_d));
        i = j;
    }
    clusters.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));

    let pad = max_edits + 4;
    let mut windows: Vec<(usize, usize)> = Vec::with_capacity(3);
    for &(_votes, diag) in clusters.iter().take(3) {
        let ws = (diag - pad as isize).max(0) as usize;
        let we = ((diag + n_len as isize + pad as isize).max(0) as usize).min(h_len);
        if we > ws && !windows.iter().any(|&(s, e)| s == ws && e == we) {
            windows.push((ws, we));
        }
    }
    windows
}

#[inline]
fn hash_kgram(slice: &[char]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &ch in slice {
        h ^= ch as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Semi-global Levenshtein alignment (free start and end inside `window`).
/// Returns `(start, end, edit_distance)` minimizing edit distance over all substrings of `window`.
fn semi_global_edit_align(
    needle: &[char],
    window: &[char],
    max_edits: usize,
) -> Option<(usize, usize, usize)> {
    let m = needle.len();
    let n = window.len();
    if m == 0 || n == 0 {
        return None;
    }
    let inf = max_edits + 1;

    // Track (cost, start_col) for each window column j in 0..=n.
    let mut prev_cost = vec![0usize; n + 1];
    let mut prev_start: Vec<usize> = (0..=n).collect();
    let mut curr_cost = vec![0usize; n + 1];
    let mut curr_start = vec![0usize; n + 1];

    for (i, &nc) in needle.iter().enumerate() {
        curr_cost[0] = i + 1;
        curr_start[0] = 0;
        let mut row_min = curr_cost[0];

        for j in 1..=n {
            let sub_cost = if nc == window[j - 1] { 0 } else { 1 };
            let diag = prev_cost[j - 1] + sub_cost;
            let del = prev_cost[j] + 1;
            let ins = curr_cost[j - 1] + 1;

            let (best_c, best_s) = if diag <= del && diag <= ins {
                (diag, prev_start[j - 1])
            } else if del <= ins {
                (del, prev_start[j])
            } else {
                (ins, curr_start[j - 1])
            };
            curr_cost[j] = best_c.min(inf);
            curr_start[j] = best_s;
            if curr_cost[j] < row_min {
                row_min = curr_cost[j];
            }
        }
        if row_min > max_edits {
            return None;
        }
        std::mem::swap(&mut prev_cost, &mut curr_cost);
        std::mem::swap(&mut prev_start, &mut curr_start);
    }

    let mut best_end = 0;
    let mut best_start = 0;
    let mut best_dist = inf;
    for j in 1..=n {
        if prev_cost[j] < best_dist {
            best_dist = prev_cost[j];
            best_start = prev_start[j];
            best_end = j;
        }
    }
    if best_dist > max_edits || best_end <= best_start {
        return None;
    }
    Some((best_start, best_end, best_dist))
}

fn align_pair_blocks(
    b1: &IndexedBlock,
    b2: &IndexedBlock,
    q_fold: &str,
    q_chars: &[char],
    require_unique: bool,
    min_fuzzy_score: f64,
) -> Option<(Vec<[f64; 4]>, f64, bool)> {
    let split = b1.folded_chars.len();
    let mut comb_str = String::with_capacity(b1.folded.len() + b2.folded.len());
    comb_str.push_str(&b1.folded);
    comb_str.push_str(&b2.folded);
    let mut comb_chars = Vec::with_capacity(split + b2.folded_chars.len());
    comb_chars.extend_from_slice(&b1.folded_chars);
    comb_chars.extend_from_slice(&b2.folded_chars);
    let is_ascii = b1.folded_is_ascii && b2.folded_is_ascii;

    let aln = align_folded_quote(
        &comb_str,
        &comb_chars,
        is_ascii,
        q_fold,
        q_chars,
        require_unique,
        min_fuzzy_score,
    )?;

    let mut rects = Vec::new();
    let mut in_b1 = false;
    let mut in_b2 = false;
    if aln.start < split {
        in_b1 = true;
        let end1 = aln.end.min(split);
        rects.extend(map_match_to_rects(b1, aln.start, end1));
    }
    if aln.end > split {
        in_b2 = true;
        let start2 = aln.start.saturating_sub(split);
        let end2 = aln.end - split;
        rects.extend(map_match_to_rects(b2, start2, end2));
    }
    if rects.is_empty() {
        return None;
    }
    Some((rects, aln.score, in_b1 && in_b2))
}

/// Fast check whether `needle` exists inside `a + b` without allocating a full copy when possible.
fn pair_contains_folded(a: &str, b: &str, needle: &str) -> bool {
    if a.contains(needle) || b.contains(needle) {
        return true;
    }
    let n_len = needle.len();
    if n_len <= 1 || a.is_empty() || b.is_empty() {
        return false;
    }
    // Check only the boundary slice [len(a) - (n_len - 1)..] + [..min(len(b), n_len - 1)].
    let tail_start = floor_char_boundary(a, a.len().saturating_sub(n_len - 1));
    let head_end = ceil_char_boundary(b, (n_len - 1).min(b.len()));
    let mut boundary = String::with_capacity((a.len() - tail_start) + head_end);
    boundary.push_str(&a[tail_start..]);
    boundary.push_str(&b[..head_end]);
    boundary.contains(needle)
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

// ---------------------------------------------------------------------------
// Span-to-rect geometry helpers
// ---------------------------------------------------------------------------

fn build_indexed_lines(
    raw_text: &str,
    block_norm_bbox: [f64; 4],
    src_lines: &[LineBox],
    dims: Option<(f64, f64)>,
) -> (Vec<IndexedLine>, bool) {
    let total_chars = raw_text.chars().count() as u32;
    if !src_lines.is_empty() {
        let mut lines = Vec::with_capacity(src_lines.len());
        let mut cursor = 0u32;
        for lb in src_lines {
            let Some(lb_norm) = normalize_bbox(lb.bbox, dims) else {
                continue;
            };
            let lb_len = if !lb.text.is_empty() {
                lb.text.chars().count() as u32
            } else {
                lb.chars.len() as u32
            };
            let start = cursor;
            let end = if lb_len > 0 {
                cursor + lb_len
            } else {
                total_chars.max(cursor)
            };
            cursor = end;
            let char_boxes: Vec<Option<[f64; 4]>> = lb
                .chars
                .iter()
                .map(|cb| normalize_bbox(cb.bbox, dims))
                .collect();
            lines.push(IndexedLine {
                raw_char_start: start,
                raw_char_end: end,
                norm_bbox: lb_norm,
                char_boxes,
            });
        }
        if !lines.is_empty() {
            return (lines, true);
        }
    }

    // No explicit lines/spans: synthesize single block-level box (multi-line `\n` split stays inside bbox).
    (
        vec![IndexedLine {
            raw_char_start: 0,
            raw_char_end: total_chars,
            norm_bbox: block_norm_bbox,
            char_boxes: Vec::new(),
        }],
        false,
    )
}

fn map_match_to_rects(blk: &IndexedBlock, f_start: usize, f_end: usize) -> Vec<[f64; 4]> {
    if f_end <= f_start || blk.raw_map.is_empty() {
        return vec![blk.norm_bbox];
    }
    let s = f_start.min(blk.raw_map.len() - 1);
    let e = (f_end - 1).min(blk.raw_map.len() - 1);
    let raw_start = blk.raw_map[s];
    let raw_end = blk.raw_map[e].saturating_add(1);

    if !blk.has_explicit_lines || blk.lines.is_empty() {
        return vec![blk.norm_bbox];
    }

    let mut rects = Vec::new();
    for line in &blk.lines {
        if line.raw_char_end <= raw_start || line.raw_char_start >= raw_end {
            continue;
        }
        let ov_start = raw_start.max(line.raw_char_start);
        let ov_end = raw_end.min(line.raw_char_end);
        let span = line.raw_char_end.saturating_sub(line.raw_char_start);

        // Exact per-character bbox union when available.
        if !line.char_boxes.is_empty() {
            let ls = (ov_start - line.raw_char_start) as usize;
            let le = ((ov_end - line.raw_char_start) as usize).min(line.char_boxes.len());
            let mut acc: Option<[f64; 4]> = None;
            for cb in &line.char_boxes[ls..le] {
                if let Some(r) = *cb {
                    acc = Some(match acc {
                        Some(a) => union_bbox(a, r),
                        None => r,
                    });
                }
            }
            if let Some(u) = acc {
                rects.push(round4_rect(clamp01_rect(u)));
                continue;
            }
        }

        // Proportional horizontal interpolation along line bbox.
        let [lx0, ly0, lx1, ly1] = line.norm_bbox;
        if span == 0 || (ov_start == line.raw_char_start && ov_end == line.raw_char_end) {
            rects.push(round4_rect([lx0, ly0, lx1, ly1]));
        } else {
            let w = (lx1 - lx0).max(0.0);
            let t0 = (ov_start - line.raw_char_start) as f64 / span as f64;
            let t1 = (ov_end - line.raw_char_start) as f64 / span as f64;
            rects.push(round4_rect(clamp01_rect([
                lx0 + w * t0,
                ly0,
                lx0 + w * t1,
                ly1,
            ])));
        }
    }

    if rects.is_empty() {
        rects.push(blk.norm_bbox);
    }
    rects
}

fn rects_look_distorted(rects: &[[f64; 4]], char_count: usize) -> bool {
    if rects.is_empty() {
        return true;
    }
    for &[x0, y0, x1, y1] in rects {
        let w = x1 - x0;
        let h = y1 - y0;
        if h > 0.14 || (w > 0.86 && char_count < 18) {
            return true;
        }
    }
    false
}

fn left_margin_bracket(block_bbox: [f64; 4]) -> [f64; 4] {
    let bx0 = block_bbox[0];
    let by0 = block_bbox[1];
    let by1 = if block_bbox[3] > by0 {
        block_bbox[3]
    } else {
        (by0 + 0.03).clamp(0.0, 1.0)
    };
    let margin_x0 = (bx0 - 0.018).max(0.01);
    let margin_x1 = (margin_x0 + 0.008).max(bx0 - 0.006).clamp(0.0, 1.0);
    round4_rect([margin_x0, by0, margin_x1, by1])
}

#[allow(clippy::too_many_arguments)]
fn margin_fallback_result(
    page: u32,
    margin_rect: [f64; 4],
    block_bbox: Option<[f64; 4]>,
    clean_quote: &str,
    section_path: &str,
    figure_id: &str,
    anchor_id: &str,
    confidence: f64,
) -> GroundResult {
    GroundResult {
        status: GroundStatus::MarginFallback,
        stage: GroundStage::MarginFallback,
        grounding_tier: GroundStage::MarginFallback.as_str().to_owned(),
        page,
        kind: "margin".to_owned(),
        rects: vec![round4_rect(clamp01_rect(margin_rect))],
        block_bbox,
        matched_text: clean_quote.to_owned(),
        section_path: section_path.to_owned(),
        figure_id: figure_id.to_owned(),
        anchor_id: anchor_id.to_owned(),
        confidence: round3(confidence.clamp(0.0, 1.0)),
        candidates: Vec::new(),
        detail: None,
    }
}

fn unmatched_result(detail: &str, candidates: Vec<GroundCandidate>) -> GroundResult {
    GroundResult {
        status: GroundStatus::Unmatched,
        stage: GroundStage::Unmatched,
        grounding_tier: GroundStage::Unmatched.as_str().to_owned(),
        page: 0,
        kind: "highlight".to_owned(),
        rects: Vec::new(),
        block_bbox: None,
        matched_text: String::new(),
        section_path: String::new(),
        figure_id: String::new(),
        anchor_id: String::new(),
        confidence: 0.0,
        candidates,
        detail: Some(detail.to_owned()),
    }
}

fn make_candidate(blk: &IndexedBlock) -> GroundCandidate {
    GroundCandidate {
        page: blk.page,
        anchor_id: blk.canonical_anchor_id.clone(),
        section_path: blk.section_path.clone(),
        snippet: compact_snippet(&blk.raw_text, 140),
    }
}

fn compact_snippet(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
        if out.chars().count() >= max_chars {
            break;
        }
    }
    out.chars().take(max_chars).collect()
}

fn normalize_bbox(raw: [f64; 4], dims: Option<(f64, f64)>) -> Option<[f64; 4]> {
    if !raw.iter().all(|v| v.is_finite()) {
        return None;
    }
    let [mut x0, mut y0, mut x1, mut y1] = raw;
    if let Some((pw, ph)) = dims {
        if pw > 0.0 && ph > 0.0 {
            let max_abs = x0.abs().max(y0.abs()).max(x1.abs()).max(y1.abs());
            if max_abs > 1.05 {
                x0 /= pw;
                x1 /= pw;
                y0 /= ph;
                y1 /= ph;
            }
        }
    } else if x0.abs().max(y0.abs()).max(x1.abs()).max(y1.abs()) > 1.05 {
        return None;
    }
    if x1 < x0 {
        std::mem::swap(&mut x0, &mut x1);
    }
    if y1 < y0 {
        std::mem::swap(&mut y0, &mut y1);
    }
    let clamped = clamp01_rect([x0, y0, x1, y1]);
    if clamped[2] <= clamped[0] || clamped[3] <= clamped[1] {
        return None;
    }
    Some(round4_rect(clamped))
}

#[inline]
fn clamp01_rect(r: [f64; 4]) -> [f64; 4] {
    [
        r[0].clamp(0.0, 1.0),
        r[1].clamp(0.0, 1.0),
        r[2].clamp(0.0, 1.0),
        r[3].clamp(0.0, 1.0),
    ]
}

#[inline]
fn round4_rect(r: [f64; 4]) -> [f64; 4] {
    [round4(r[0]), round4(r[1]), round4(r[2]), round4(r[3])]
}

#[inline]
fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

#[inline]
fn round3(v: f64) -> f64 {
    (v * 1_000.0).round() / 1_000.0
}

#[inline]
fn union_bbox(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

fn dedup_rects(rects: &mut Vec<[f64; 4]>) {
    let mut seen: Vec<[f64; 4]> = Vec::with_capacity(rects.len());
    for &r in rects.iter() {
        if !seen.iter().any(|&s| {
            (s[0] - r[0]).abs() < 1e-6
                && (s[1] - r[1]).abs() < 1e-6
                && (s[2] - r[2]).abs() < 1e-6
                && (s[3] - r[3]).abs() < 1e-6
        }) {
            seen.push(r);
        }
    }
    *rects = seen;
}

fn caption_match_tier(text: &str, parsed: &ParsedObjectId) -> Option<f64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let prefixes: &[&str] = match parsed.kind {
        ObjectKind::Figure => &["figure", "fig.", "fig"],
        ObjectKind::Table => &["table", "tbl.", "tbl"],
    };
    let lower = trimmed.to_ascii_lowercase();
    for line in lower.lines() {
        let lt = line.trim_start();
        for prefix in prefixes {
            if let Some(rest) = lt.strip_prefix(prefix) {
                let rest = rest.trim_start_matches([' ', '\t']);
                let rest_no_zeros = rest.trim_start_matches('0');
                let target_num = parsed.number.as_str();
                let matched_rest = if let Some(after) = rest_no_zeros.strip_prefix(target_num) {
                    Some(after)
                } else if target_num == "0" {
                    rest.strip_prefix('0')
                } else {
                    rest.strip_prefix(target_num)
                };
                if let Some(after) = matched_rest {
                    // Word boundary check after number
                    if after
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphanumeric())
                    {
                        continue;
                    }
                    let after_trim = after.trim_start();
                    let is_head =
                        lt.len() == lower.trim_start().len() || lower.trim_start().starts_with(lt);
                    if let Some(first) = after_trim.chars().next() {
                        if matches!(first, ':' | '.' | '-' | '–' | '—' | '|') {
                            return Some(if is_head { 3.0 } else { 2.0 });
                        }
                        if first.is_ascii_alphanumeric() || first == '(' || first == '[' {
                            return Some(2.0);
                        }
                    } else {
                        return Some(2.0);
                    }
                    if trimmed.len() <= 450 {
                        return Some(1.0);
                    }
                }
            }
        }
    }
    None
}

fn caption_overlap(a: &str, b: &str) -> f64 {
    let fa = fold_text(a);
    let fb = fold_text(b);
    if !fa.is_empty() && !fb.is_empty() {
        let pa: String = fa.chars().take(64).collect();
        let pb: String = fb.chars().take(64).collect();
        if fb.contains(&pa) || fa.contains(&pb) {
            return 1.0;
        }
    }
    let ta = tokenize(a);
    let tb = tokenize(b);
    if ta.is_empty() || tb.is_empty() {
        return 0.0;
    }
    let inter = ta.iter().filter(|t| tb.contains(*t)).count();
    inter as f64 / ta.len().min(tb.len()).max(1) as f64
}

fn parse_object_page_block(unit_id: &str, raw_label: &str) -> (Option<u32>, Option<String>) {
    for candidate in [unit_id, raw_label] {
        let s = candidate.trim().to_ascii_lowercase();
        for tag in ["figure:p", "table:p"] {
            if let Some(idx) = s.rfind(tag) {
                let rest = &s[idx + tag.len()..];
                if let Some((p_str, b_str)) = rest.split_once(':') {
                    if let Ok(page) = p_str.parse::<u32>() {
                        if page >= 1 && !b_str.is_empty() {
                            return (Some(page), Some(b_str.to_owned()));
                        }
                    }
                }
            }
        }
    }
    (None, None)
}

// ---------------------------------------------------------------------------
// JSONL / Inventory artifact loaders
// ---------------------------------------------------------------------------

/// Load structured blocks from a `blocks.structured.jsonl` file, skipping malformed lines.
pub fn load_blocks_jsonl(path: &Path) -> Result<Vec<GroundBlock>, GroundError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(path)?;
    let mut blocks = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(blk) = serde_json::from_str::<GroundBlock>(trimmed) {
            if !blk.text.trim().is_empty() && blk.bbox.is_some() {
                blocks.push(blk);
            }
        }
    }
    Ok(blocks)
}

/// Load object entries from `figure_inventory.json` or `table_inventory.json`.
pub fn load_inventory_json(path: &Path, kind: ObjectKind) -> Result<Vec<ObjectEntry>, GroundError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(path)?;
    let root: Value = serde_json::from_str(&raw)?;
    Ok(parse_inventory_value(&root, kind))
}

/// Parse a `figure_inventory.json` or `table_inventory.json` JSON value into [`ObjectEntry`] rows.
pub fn parse_inventory_value(root: &Value, kind: ObjectKind) -> Vec<ObjectEntry> {
    let buckets: &[(&str, &str)] = match kind {
        ObjectKind::Figure => &[
            ("matched_figures", "matched"),
            ("figures", "matched"),
            ("ambiguous_figures", "hold"),
            ("held_figures", "hold"),
            ("unmatched_legends", "hold"),
            ("unmatched_assets", "hold"),
            ("unresolved_clusters", "hold"),
        ],
        ObjectKind::Table => &[
            ("matched_tables", "matched"),
            ("tables", "matched"),
            ("held_tables", "hold"),
            ("unmatched_captions", "hold"),
            ("unmatched_assets", "hold"),
        ],
    };

    let mut out = Vec::new();
    for &(key, status_lbl) in buckets {
        let Some(entries) = root.get(key).and_then(Value::as_array) else {
            continue;
        };
        for entry in entries {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            let page = obj
                .get("page")
                .and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                })
                .unwrap_or(1)
                .max(1) as u32;
            let Some(bbox) = extract_inventory_bbox(obj, page) else {
                continue;
            };
            let id = extract_inventory_id(obj, kind);
            let mut label = obj
                .get("label")
                .or_else(|| obj.get("object_label"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            if label.is_empty() {
                label = synthesize_inventory_label(obj, kind);
            }
            let caption_text = obj
                .get("caption_text")
                .or_else(|| obj.get("caption"))
                .or_else(|| obj.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let section_path = obj
                .get("section_path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let page_width = obj.get("page_width").and_then(Value::as_f64);
            let page_height = obj.get("page_height").and_then(Value::as_f64);
            let status = obj
                .get("association_status")
                .or_else(|| obj.get("status"))
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| status_lbl.to_owned());
            let confidence = obj
                .get("confidence")
                .and_then(Value::as_f64)
                .unwrap_or(if status == "matched" { 1.0 } else { 0.7 });
            let caption_block_id = obj
                .get("legend_block_id")
                .or_else(|| obj.get("caption_block_id"))
                .map(value_to_string)
                .unwrap_or_default();
            let mut asset_block_ids = Vec::new();
            if let Some(arr) = obj.get("asset_block_ids").and_then(Value::as_array) {
                for v in arr {
                    let s = value_to_string(v);
                    if !s.is_empty() {
                        asset_block_ids.push(s);
                    }
                }
            }
            if let Some(aid) = obj.get("asset_block_id").map(value_to_string) {
                if !aid.is_empty() && !asset_block_ids.contains(&aid) {
                    asset_block_ids.push(aid);
                }
            }
            let mut associated_text_block_ids: Vec<String> = Vec::new();
            for key in ["associated_text_block_ids", "inner_text_block_ids"] {
                if let Some(arr) = obj.get(key).and_then(Value::as_array) {
                    for v in arr {
                        let s = value_to_string(v);
                        if !s.is_empty() && !associated_text_block_ids.contains(&s) {
                            associated_text_block_ids.push(s);
                        }
                    }
                }
            }

            out.push(ObjectEntry {
                id,
                kind,
                page,
                bbox,
                page_width,
                page_height,
                label,
                caption_text,
                section_path,
                confidence,
                status,
                caption_block_id,
                asset_block_ids,
                associated_text_block_ids,
            });
        }
    }
    out
}

fn extract_inventory_id(obj: &Map<String, Value>, kind: ObjectKind) -> String {
    for key in ["figure_id", "table_id", "id"] {
        if let Some(v) = obj.get(key) {
            let s = value_to_string(v);
            if !s.is_empty() {
                return s;
            }
        }
    }
    match kind {
        ObjectKind::Table => {
            if let Some(num) = obj
                .get("table_number")
                .or_else(|| obj.get("formal_table_number"))
            {
                let s = value_to_string(num);
                if let Ok(n) = s.parse::<u32>() {
                    return format!("table_{n:03}");
                }
            }
        }
        ObjectKind::Figure => {
            if let Some(num) = obj.get("figure_number") {
                let s = value_to_string(num);
                if let Ok(n) = s.parse::<u32>() {
                    return format!("figure_{n:03}");
                }
            }
        }
    }
    String::new()
}

fn synthesize_inventory_label(obj: &Map<String, Value>, kind: ObjectKind) -> String {
    match kind {
        ObjectKind::Figure => {
            if let Some(num) = obj.get("figure_number").map(value_to_string) {
                if !num.is_empty() {
                    return format!("Figure {num}");
                }
            }
        }
        ObjectKind::Table => {
            if let Some(num) = obj
                .get("table_number")
                .or_else(|| obj.get("formal_table_number"))
                .map(value_to_string)
            {
                if !num.is_empty() {
                    return format!("Table {num}");
                }
            }
        }
    }
    String::new()
}

fn extract_inventory_bbox(obj: &Map<String, Value>, page_no: u32) -> Option<[f64; 4]> {
    for key in [
        "cluster_bbox",
        "crop_bbox",
        "bbox",
        "asset_bbox",
        "render_bbox",
    ] {
        if let Some(r) = obj.get(key).and_then(parse_bbox_value) {
            return Some(r);
        }
    }
    for (arr_key, sub_key) in [("matched_assets", "bbox"), ("segments", "asset_bbox")] {
        let Some(items) = obj.get(arr_key).and_then(Value::as_array) else {
            continue;
        };
        let mut page_boxes = Vec::new();
        let mut any_boxes = Vec::new();
        for item in items {
            let Some(io) = item.as_object() else {
                continue;
            };
            let Some(r) = io
                .get(sub_key)
                .or_else(|| io.get("bbox"))
                .and_then(parse_bbox_value)
            else {
                continue;
            };
            any_boxes.push(r);
            let ipage = io.get("page").and_then(Value::as_u64).map(|p| p as u32);
            if ipage.is_none() || ipage == Some(page_no) {
                page_boxes.push(r);
            }
        }
        let chosen = if !page_boxes.is_empty() {
            page_boxes
        } else {
            any_boxes
        };
        if !chosen.is_empty() {
            return chosen.into_iter().reduce(union_bbox);
        }
    }
    None
}

fn parse_bbox_value(val: &Value) -> Option<[f64; 4]> {
    if let Some(arr) = val.as_array() {
        if arr.len() < 4 {
            return None;
        }
        let coords = [
            arr[0].as_f64()?,
            arr[1].as_f64()?,
            arr[2].as_f64()?,
            arr[3].as_f64()?,
        ];
        return coords.iter().all(|v| v.is_finite()).then_some(coords);
    }
    if let Some(obj) = val.as_object() {
        let coords = [
            obj.get("x0")?.as_f64()?,
            obj.get("y0")?.as_f64()?,
            obj.get("x1")?.as_f64()?,
            obj.get("y1")?.as_f64()?,
        ];
        return coords.iter().all(|v| v.is_finite()).then_some(coords);
    }
    None
}

/// Expose CJK check for callers or tests inspecting normalization boundaries.
#[allow(dead_code)]
fn _uses_cjk(ch: char) -> bool {
    is_cjk_ideograph(ch)
}
