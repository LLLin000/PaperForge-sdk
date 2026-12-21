//! Pure, zero-network multi-format academic document normalization layer.
//!
//! Shared across `Paperforge-fetch`, `PaperForge`, and `PaperForge-ocr` to
//! detect input document formats and normalize structured fulltext payloads
//! (PMC JATS XML, publisher HTML, Markdown, and plain text) into a unified
//! [`NormalizedDocument`] intermediate representation without network, browser,
//! or heavy parsing dependencies.

pub mod detect;
mod html;
mod jats;
mod markdown;
mod text;

pub use detect::{detect_format, DocumentFormat};
pub use html::normalize_html;
pub use jats::normalize_jats_xml;
pub use markdown::{normalize_markdown, normalize_plain_text};

use paperforge_protocol::{DocumentBlock, DocumentIR};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Error returned by [`normalize_bytes`] when raw bytes cannot be normalized
/// directly in memory.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum FormatError {
    #[error("input payload is empty")]
    EmptyInput,
    #[error("input payload is not valid UTF-8: {0}")]
    InvalidUtf8(#[from] std::str::Utf8Error),
    #[error("PDF payload requires PDF/OCR extraction pipeline")]
    PdfRequiresOcr,
    #[error("unsupported binary document format: {0:?}")]
    UnsupportedFormat(DocumentFormat),
}

/// Hierarchical section extracted from an academic document.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct NormalizedSection {
    pub id: String,
    pub level: u8,
    pub heading: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sec_type: Option<String>,
    #[serde(default)]
    pub paragraphs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subsections: Vec<NormalizedSection>,
}

/// Flat ordered block emitted from a normalized document for downstream OCR
/// bypass (`blocks.raw.jsonl`), grounding, and RAG chunking pipelines.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NormalizedBlock {
    pub block_id: String,
    pub role: String,
    pub section_path: String,
    pub text: String,
    pub order: usize,
}

/// Unified, format-agnostic representation of a normalized academic document.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NormalizedDocument {
    pub format: DocumentFormat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abstract_text: Option<String>,
    #[serde(default)]
    pub sections: Vec<NormalizedSection>,
    #[serde(default)]
    pub blocks: Vec<NormalizedBlock>,
    #[serde(default)]
    pub references: Vec<String>,
    pub fulltext_markdown: String,
}

impl NormalizedDocument {
    pub(crate) fn empty(format: DocumentFormat) -> Self {
        Self {
            format,
            title: None,
            doi: None,
            abstract_text: None,
            sections: Vec::new(),
            blocks: Vec::new(),
            references: Vec::new(),
            fulltext_markdown: String::new(),
        }
    }

    /// Convert this normalized document into a protocol [`DocumentIR`] envelope
    /// suitable for cross-tool exchange (`paperforge-protocol`).
    pub fn to_document_ir(&self, doc_id: impl Into<String>) -> DocumentIR {
        let blocks = self
            .blocks
            .iter()
            .map(|b| {
                let section_path = if b.section_path.is_empty() {
                    Vec::new()
                } else {
                    b.section_path.split(" > ").map(|s| s.to_string()).collect()
                };
                DocumentBlock {
                    block_id: b.block_id.clone(),
                    page: 1,
                    role: b.role.clone(),
                    text: b.text.clone(),
                    bbox: None,
                    section_path,
                    metadata: serde_json::Map::new(),
                }
            })
            .collect();
        let mut metadata = serde_json::Map::new();
        metadata.insert(
            "source_format".to_string(),
            serde_json::Value::String(self.format.as_str().to_string()),
        );
        if let Some(doi) = &self.doi {
            metadata.insert("doi".to_string(), serde_json::Value::String(doi.clone()));
        }
        DocumentIR {
            doc_id: doc_id.into(),
            title: self.title.clone(),
            source_path: None,
            page_count: 1,
            blocks,
            metadata,
            ..DocumentIR::default()
        }
    }
}

/// Detect the format of `bytes` and normalize structured text formats into a
/// [`NormalizedDocument`].
///
/// PDF payloads return [`FormatError::PdfRequiresOcr`] because binary PDF
/// layout parsing / OCR lives outside this pure text normalization crate.
pub fn normalize_bytes(
    bytes: &[u8],
    filename_hint: Option<&str>,
    content_type: Option<&str>,
) -> Result<NormalizedDocument, FormatError> {
    if bytes.is_empty() {
        return Err(FormatError::EmptyInput);
    }
    let format = detect_format(bytes, filename_hint, content_type);
    match format {
        DocumentFormat::Pdf => Err(FormatError::PdfRequiresOcr),
        DocumentFormat::Unknown => Err(FormatError::UnsupportedFormat(DocumentFormat::Unknown)),
        DocumentFormat::JatsXml => {
            let text = std::str::from_utf8(bytes)?;
            Ok(normalize_jats_xml(text))
        }
        DocumentFormat::PublisherHtml => {
            let text = std::str::from_utf8(bytes)?;
            Ok(normalize_html(text))
        }
        DocumentFormat::Markdown => {
            let text = std::str::from_utf8(bytes)?;
            Ok(normalize_markdown(text))
        }
        DocumentFormat::PlainText => {
            let text = std::str::from_utf8(bytes)?;
            Ok(normalize_plain_text(text))
        }
    }
}
