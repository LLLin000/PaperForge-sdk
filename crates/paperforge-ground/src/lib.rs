//! Blazing-fast, error-tolerant PDF & OCR-IR grounding and sidecar annotation
//! engine for PaperForge.
//!
//! Modules:
//! - [`fold`]: Unicode/LaTeX/ligature/micro/accent folding, CJK bigram tokenization,
//!   and canonical figure/table object ID parsing.
//! - [`engine`]: 3-stage grounding engine (`GroundingIndex`) backed by an in-memory
//!   inverted token index, adaptive k-gram + banded semi-global alignment, cross-column
//!   rescue, honest margin fallback, object grounding, and retrieval hit grounding.
//! - [`annotations`]: non-destructive `annotations.jsonl` event log schema, clamping
//!   validators, corrupt-line-tolerant replay, and atomic append/compaction helpers.

pub mod annotations;
pub mod engine;
pub mod fold;

pub use annotations::{
    append_events, atomic_write_file, compact_jsonl_if_needed, generate_ann_id,
    load_active_annotations, load_active_annotations_with_diagnostics, load_protocol_sidecar,
    normalize_rect, normalize_rects, replay_jsonl_bytes, scan_jsonl_bytes, scan_jsonl_file,
    sort_annotations, utcnow_iso, AnnotationAuthor, AnnotationColor, AnnotationError,
    AnnotationEvent, AnnotationIntent, AnnotationKind, AnnotationPatch, AnnotationRecord,
    AnnotationStyle, ProvenanceStatus, ScanResult, COMPACT_MIN_LINES, VALID_AUTHORS, VALID_COLORS,
    VALID_INTENTS, VALID_KINDS, VALID_SHAPE_TYPES,
};
pub use engine::{
    canonical_block_anchor_id, load_blocks_jsonl, load_inventory_json, parse_inventory_value,
    CharBox, GroundBlock, GroundCandidate, GroundError, GroundRequest, GroundResult, GroundStage,
    GroundStatus, GroundingHit, GroundingIndex, HitGrounding, LineBox, ObjectEntry,
};
pub use fold::{
    fold_char, fold_text, fold_text_with_map, is_cjk_ideograph, normalize_object_id,
    normalize_text, parse_object_id, tokenize, tokenize_vec, tokenize_with_digits,
    unwrap_latex_math, ObjectKind, ParsedObjectId,
};
pub use paperforge_protocol::{
    AnnotationSidecar, DocumentBlock, DocumentIR, GroundingAnchor, PROTOCOL_VERSION,
};
