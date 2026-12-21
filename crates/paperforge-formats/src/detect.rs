//! Magic-byte, MIME content-type, and filename extension format detection.

use serde::{Deserialize, Serialize};

/// Supported input document formats for PaperForge ingestion.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum DocumentFormat {
    Pdf,
    JatsXml,
    PublisherHtml,
    Markdown,
    PlainText,
    #[default]
    Unknown,
}

impl DocumentFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::JatsXml => "jats_xml",
            Self::PublisherHtml => "publisher_html",
            Self::Markdown => "markdown",
            Self::PlainText => "plain_text",
            Self::Unknown => "unknown",
        }
    }
}

/// Detect the [`DocumentFormat`] of raw document bytes using magic bytes first,
/// then MIME `content_type`, then `filename_hint`, then lightweight text
/// structure heuristics.
pub fn detect_format(
    bytes: &[u8],
    filename_hint: Option<&str>,
    content_type: Option<&str>,
) -> DocumentFormat {
    if bytes.is_empty() {
        return format_from_hints(filename_hint, content_type);
    }

    // 1. Definitive binary magic: PDF
    if looks_like_pdf(bytes) {
        return DocumentFormat::Pdf;
    }

    // Reject obvious non-UTF-8 binary blobs (ignoring BOM/trailing partial byte checks)
    let sample = &bytes[..bytes.len().min(4096)];
    if contains_binary_nul(sample) {
        return DocumentFormat::Unknown;
    }

    let head = String::from_utf8_lossy(sample);
    let head_trimmed = head.trim_start_matches('\u{feff}').trim_start();
    let head_lower = head_trimmed.to_ascii_lowercase();

    // 2. Strong content signatures: JATS/PMC XML vs HTML
    if looks_like_jats_xml(&head_lower) {
        return DocumentFormat::JatsXml;
    }
    if looks_like_html(&head_lower) {
        return DocumentFormat::PublisherHtml;
    }

    // 3. Generic XML hint (when XML declaration is present, inspect for JATS/XML hints)
    if head_lower.starts_with("<?xml") {
        let ct_lower = content_type.unwrap_or("").to_ascii_lowercase();
        let fn_lower = filename_hint.unwrap_or("").to_ascii_lowercase();
        if ct_lower.contains("jats")
            || ct_lower.contains("xml")
            || fn_lower.ends_with(".nxml")
            || fn_lower.ends_with(".xml")
            || head_lower.contains("<article")
            || head_lower.contains("<pmc-articleset")
            || head_lower.contains("<tei")
        {
            return DocumentFormat::JatsXml;
        }
    }

    // 4. Caller-supplied content-type and filename hints
    let hint_fmt = format_from_hints(filename_hint, content_type);
    if hint_fmt != DocumentFormat::Unknown {
        return hint_fmt;
    }

    // 5. Fallback text heuristics
    if std::str::from_utf8(sample).is_err() && std::str::from_utf8(bytes).is_err() {
        return DocumentFormat::Unknown;
    }
    if looks_like_markdown(head_trimmed) {
        return DocumentFormat::Markdown;
    }
    if !head_trimmed.is_empty() {
        return DocumentFormat::PlainText;
    }
    DocumentFormat::Unknown
}

fn looks_like_pdf(bytes: &[u8]) -> bool {
    let trimmed = trim_leading_ascii_ws(bytes);
    trimmed.starts_with(b"%PDF-")
}

fn trim_leading_ascii_ws(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .unwrap_or(bytes.len());
    &bytes[start..]
}

fn contains_binary_nul(bytes: &[u8]) -> bool {
    bytes.contains(&0)
}

fn looks_like_jats_xml(head_lower: &str) -> bool {
    let has_xml_root = head_lower.contains("<pmc-articleset")
        || head_lower.contains("<jats:article")
        || head_lower.contains("jats-archiving")
        || head_lower.contains("jats-publishing")
        || head_lower.contains("dtd-version=")
        || (head_lower.contains("<article")
            && (head_lower.contains("<front")
                || head_lower.contains("<article-meta")
                || head_lower.contains("<journal-meta")
                || head_lower.contains("article-type=")
                || head_lower.contains("xmlns")));
    has_xml_root && !head_lower.contains("<!doctype html") && !head_lower.contains("<html")
}

fn looks_like_html(head_lower: &str) -> bool {
    head_lower.starts_with("<!doctype html")
        || head_lower.contains("<html")
        || head_lower.contains("just a moment")
        || (head_lower.contains("<head") && head_lower.contains("<meta"))
        || (head_lower.contains("<body") && head_lower.contains("</body"))
}

fn looks_like_markdown(head_trimmed: &str) -> bool {
    if head_trimmed.starts_with("---\n") || head_trimmed.starts_with("---\r\n") {
        return true;
    }
    let mut md_signals = 0usize;
    for line in head_trimmed.lines().take(24) {
        let t = line.trim_start();
        let is_strong = ((t.starts_with("# ") || t.starts_with("## ") || t.starts_with("### "))
            && t.len() > 3)
            || t.starts_with("> [!abstract]")
            || t.starts_with("- **");
        let is_weak = ((t.starts_with("- ") || t.starts_with("* ")) && t.len() > 4)
            || (t.starts_with('|') && t.ends_with('|') && t.matches('|').count() >= 3);
        if is_strong {
            md_signals += 2;
        } else if is_weak {
            md_signals += 1;
        }
    }
    md_signals >= 2
}

fn format_from_hints(filename_hint: Option<&str>, content_type: Option<&str>) -> DocumentFormat {
    if let Some(ct) = content_type {
        let mime = ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        match mime.as_str() {
            "application/pdf" | "application/x-pdf" => return DocumentFormat::Pdf,
            "application/jats+xml"
            | "application/vnd.jats+xml"
            | "application/xml"
            | "text/xml" => return DocumentFormat::JatsXml,
            "text/html" | "application/xhtml+xml" => return DocumentFormat::PublisherHtml,
            "text/markdown" | "text/x-markdown" => return DocumentFormat::Markdown,
            "text/plain" => return DocumentFormat::PlainText,
            _ => {
                if mime.contains("jats") {
                    return DocumentFormat::JatsXml;
                }
            }
        }
    }

    if let Some(name) = filename_hint {
        let lower = name.trim().to_ascii_lowercase();
        if lower.ends_with(".pdf") {
            return DocumentFormat::Pdf;
        }
        if lower.ends_with(".nxml") || lower.ends_with(".jats.xml") || lower.ends_with(".xml") {
            return DocumentFormat::JatsXml;
        }
        if lower.ends_with(".html") || lower.ends_with(".htm") || lower.ends_with(".xhtml") {
            return DocumentFormat::PublisherHtml;
        }
        if lower.ends_with(".md") || lower.ends_with(".markdown") {
            return DocumentFormat::Markdown;
        }
        if lower.ends_with(".txt") {
            return DocumentFormat::PlainText;
        }
    }

    DocumentFormat::Unknown
}
