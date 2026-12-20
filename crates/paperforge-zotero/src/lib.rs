//! Read-only Zotero SQLite, Better BibTeX JSON, and ADR-011 path bridge for PaperForge.
//!
//! Provides:
//! - [`discover`]: cross-OS `profiles.ini` / `prefs.js` discovery of Zotero data & linked attachment dirs
//! - [`sqlite`]: lock-free RAII temp snapshot reader for `zotero.sqlite` (+ optional `better-bibtex.sqlite`)
//! - [`bbt`]: Better BibTeX `library.json` export parser into the exact same unified model
//! - [`paths`]: ADR-011 (D-01..D-08) path normalization, hybrid main PDF selection, and wikilink formatting
//! - Clean conversion from [`ZoteroItem`] / [`ZoteroLibrary`] to [`paperforge_protocol::BibItem`]

pub mod bbt;
pub mod discover;
pub mod paths;
pub mod sqlite;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;

pub use paperforge_protocol::{BibItem, PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Errors produced by Zotero discovery, SQLite snapshot reading, or BBT parsing.
#[derive(Debug)]
pub enum ZoteroError {
    /// Required file (`zotero.sqlite` or BBT export JSON) was not found.
    NotFound(PathBuf),
    /// Collection scope was omitted or empty (`ZoteroScopeRequiredError`).
    ScopeRequired(String),
    /// One or more requested collection keys/names/paths matched no active collection (`ZoteroScopeInvalidError`).
    ScopeInvalid { invalid_tokens: Vec<String> },
    /// Input JSON was not a valid Better BibTeX JSON export (e.g., CSL JSON).
    InvalidExport(String),
    /// Failed to obtain a consistent read-only SQLite snapshot.
    SnapshotFailed(String),
    /// Underlying SQLite error.
    Sqlite(rusqlite::Error),
    /// Filesystem I/O error.
    Io(std::io::Error),
    /// JSON parsing error.
    Json(serde_json::Error),
}

impl fmt::Display for ZoteroError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(p) => write!(f, "Zotero resource not found: {}", p.display()),
            Self::ScopeRequired(msg) => write!(f, "{msg}"),
            Self::ScopeInvalid { invalid_tokens } => write!(
                f,
                "Configured zotero_selected_collections matched no active Zotero collections: {invalid_tokens:?}"
            ),
            Self::InvalidExport(msg) => write!(f, "{msg}"),
            Self::SnapshotFailed(msg) => write!(f, "{msg}"),
            Self::Sqlite(e) => write!(f, "SQLite error: {e}"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Json(e) => write!(f, "JSON error: {e}"),
        }
    }
}

impl std::error::Error for ZoteroError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sqlite(e) => Some(e),
            Self::Io(e) => Some(e),
            Self::Json(e) => Some(e),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for ZoteroError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sqlite(value)
    }
}

impl From<std::io::Error> for ZoteroError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<serde_json::Error> for ZoteroError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

/// Collection-scope policy for SQLite library reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeMode {
    /// Explicitly authorize reading every active collection and unfiled item.
    AllowAll,
    /// Restrict output to the given collection keys, full paths, or names (plus descendants).
    Selected(Vec<String>),
}

impl Default for ScopeMode {
    fn default() -> Self {
        Self::Selected(Vec::new())
    }
}

/// Options controlling [`sqlite::read_library`] and [`sqlite::read_bib_items`].
#[derive(Debug, Clone, Default)]
pub struct LibraryOptions {
    pub scope: ScopeMode,
    /// Optional explicit Zotero `libraryID` allowlist (defaults to personal user libraries).
    pub library_ids: Option<Vec<i64>>,
    /// Optional explicit main-PDF locks keyed by item key.
    pub main_pdf_locks: HashMap<String, String>,
}

impl LibraryOptions {
    pub fn allow_all() -> Self {
        Self {
            scope: ScopeMode::AllowAll,
            ..Self::default()
        }
    }

    pub fn collections(selected: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            scope: ScopeMode::Selected(selected.into_iter().map(Into::into).collect()),
            ..Self::default()
        }
    }
}

/// Hierarchical Zotero collection metadata with direct and subtree item counts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ZoteroCollection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    pub key: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_key: Option<String>,
    pub path: String,
    pub direct_item_count: usize,
    pub item_count: usize,
    pub top_level: bool,
}

/// Ordered creator record (author, editor, contributor, etc.).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ZoteroCreator {
    pub creator_type: String,
    #[serde(default)]
    pub first_name: String,
    #[serde(default)]
    pub last_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl ZoteroCreator {
    /// Human-readable display name matching `paperforge/adapters/bbt.py::extract_authors`.
    pub fn display_name(&self) -> String {
        let joined = [self.first_name.trim(), self.last_name.trim()]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !joined.is_empty() {
            joined
        } else {
            self.name.clone().unwrap_or_default().trim().to_string()
        }
    }
}

/// Role assigned to an attachment by ADR-011 D-02 hybrid main PDF selection.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentRole {
    Main,
    Supplementary,
    #[default]
    Other,
}

/// Explicit PDF resolution failure code (ADR-011 D-06).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PathError {
    NotFound,
    Invalid,
    PermissionDenied,
}

impl PathError {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::Invalid => "invalid",
            Self::PermissionDenied => "permission_denied",
        }
    }
}

/// Normalized Zotero attachment record.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ZoteroAttachment {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub title: String,
    /// Canonical ADR-011 path (`storage:KEY/file.pdf`, `attachments:...`, or `absolute:<posix>`).
    pub path: String,
    /// Original un-normalized input path (ADR-011 D-03).
    #[serde(default)]
    pub raw_path: String,
    /// Extracted 8-character Zotero storage key when applicable (ADR-011 D-04).
    #[serde(default)]
    pub zotero_storage_key: String,
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub link_mode: i32,
    #[serde(default)]
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<PathBuf>,
    #[serde(default)]
    pub role: AttachmentRole,
}

/// Rich unified Zotero bibliographic item shared across SQLite and BBT JSON adapters.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ZoteroItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<i64>,
    pub key: String,
    #[serde(default)]
    pub item_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cite_key: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub creators: Vec<ZoteroCreator>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abstract_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal_abbreviation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issn: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pages: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pmcid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arxiv_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub collection_keys: Vec<String>,
    #[serde(default)]
    pub collections: Vec<String>,
    #[serde(default)]
    pub attachments: Vec<ZoteroAttachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_pdf: Option<String>,
    #[serde(default)]
    pub supplementary: Vec<String>,
    #[serde(default)]
    pub pdf_selection_conflict: bool,
    #[serde(default)]
    pub locked_main_pdf: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_error: Option<PathError>,
}

impl ZoteroItem {
    /// Display names of creators with `creator_type == "author"`.
    pub fn authors(&self) -> Vec<String> {
        self.creators
            .iter()
            .filter(|c| c.creator_type == "author")
            .map(ZoteroCreator::display_name)
            .filter(|s| !s.is_empty())
            .collect()
    }

    /// Display names of creators with `creator_type == "editor"`.
    pub fn editors(&self) -> Vec<String> {
        self.creators
            .iter()
            .filter(|c| c.creator_type == "editor")
            .map(ZoteroCreator::display_name)
            .filter(|s| !s.is_empty())
            .collect()
    }

    /// Reference to the selected main PDF attachment, if any.
    pub fn main_pdf_attachment(&self) -> Option<&ZoteroAttachment> {
        self.attachments
            .iter()
            .find(|a| a.role == AttachmentRole::Main)
    }

    /// Convert cleanly to [`paperforge_protocol::BibItem`].
    pub fn to_bib_item(&self) -> BibItem {
        let mut metadata = Map::new();
        if !self.item_type.is_empty() {
            metadata.insert(
                "item_type".to_string(),
                Value::String(self.item_type.clone()),
            );
        }
        if let Some(v) = &self.journal_abbreviation {
            metadata.insert("journal_abbreviation".to_string(), Value::String(v.clone()));
        }
        if let Some(v) = &self.issn {
            metadata.insert("issn".to_string(), Value::String(v.clone()));
        }
        if let Some(v) = &self.volume {
            metadata.insert("volume".to_string(), Value::String(v.clone()));
        }
        if let Some(v) = &self.issue {
            metadata.insert("issue".to_string(), Value::String(v.clone()));
        }
        if let Some(v) = &self.pages {
            metadata.insert("pages".to_string(), Value::String(v.clone()));
        }
        if let Some(v) = &self.date {
            metadata.insert("date".to_string(), Value::String(v.clone()));
        }
        if let Some(v) = &self.pmcid {
            metadata.insert("pmcid".to_string(), Value::String(v.clone()));
        }
        if let Some(v) = &self.extra {
            metadata.insert("extra".to_string(), Value::String(v.clone()));
        }
        let editors = self.editors();
        if !editors.is_empty() {
            metadata.insert(
                "editors".to_string(),
                Value::Array(editors.into_iter().map(Value::String).collect()),
            );
        }
        if let Some(main) = self.main_pdf_attachment() {
            metadata.insert("pdf_path".to_string(), Value::String(main.path.clone()));
            if !main.raw_path.is_empty() {
                metadata.insert(
                    "bbt_path_raw".to_string(),
                    Value::String(main.raw_path.clone()),
                );
            }
            if !main.zotero_storage_key.is_empty() {
                metadata.insert(
                    "zotero_storage_key".to_string(),
                    Value::String(main.zotero_storage_key.clone()),
                );
            }
        }
        if !self.supplementary.is_empty() {
            metadata.insert(
                "supplementary".to_string(),
                Value::Array(
                    self.supplementary
                        .iter()
                        .cloned()
                        .map(Value::String)
                        .collect(),
                ),
            );
        }
        if self.pdf_selection_conflict {
            metadata.insert("pdf_selection_conflict".to_string(), Value::Bool(true));
        }
        if self.locked_main_pdf {
            metadata.insert("locked_main_pdf".to_string(), Value::Bool(true));
        }
        if let Some(err) = self.path_error {
            metadata.insert(
                "path_error".to_string(),
                Value::String(err.as_str().to_string()),
            );
        }

        // Order attachments with main PDF first, then supplementary, then any others.
        let mut ordered_paths = Vec::with_capacity(self.attachments.len());
        for role in [
            AttachmentRole::Main,
            AttachmentRole::Supplementary,
            AttachmentRole::Other,
        ] {
            for att in self.attachments.iter().filter(|a| a.role == role) {
                let p = att
                    .resolved_path
                    .clone()
                    .unwrap_or_else(|| PathBuf::from(&att.path));
                ordered_paths.push(p);
            }
        }

        BibItem {
            item_key: self.key.clone(),
            cite_key: self.cite_key.clone(),
            title: self.title.clone(),
            authors: self.authors(),
            year: self.year,
            venue: self
                .publication_title
                .clone()
                .or_else(|| self.journal_abbreviation.clone()),
            doi: self.doi.clone(),
            pmid: self.pmid.clone(),
            arxiv_id: self.arxiv_id.clone(),
            url: self.url.clone(),
            abstract_text: self.abstract_text.clone(),
            tags: self.tags.clone(),
            collections: self.collections.clone(),
            attachments: ordered_paths,
            metadata,
        }
    }
}

impl From<&ZoteroItem> for BibItem {
    fn from(value: &ZoteroItem) -> Self {
        value.to_bib_item()
    }
}

impl From<ZoteroItem> for BibItem {
    fn from(value: ZoteroItem) -> Self {
        value.to_bib_item()
    }
}

/// Unified Zotero library returned by both SQLite snapshot and BBT JSON adapters.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ZoteroLibrary {
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zotero_dir: Option<PathBuf>,
    pub total_papers: usize,
    #[serde(default)]
    pub collections: Vec<ZoteroCollection>,
    #[serde(default)]
    pub items: Vec<ZoteroItem>,
}

impl ZoteroLibrary {
    /// Convert all items in this library into [`paperforge_protocol::BibItem`] records.
    pub fn to_bib_items(&self) -> Vec<BibItem> {
        self.items.iter().map(ZoteroItem::to_bib_item).collect()
    }
}

/// Derived collection metadata mirroring `paperforge/adapters/bbt.py::collection_fields`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CollectionFields {
    pub collections: Vec<String>,
    pub collection_tags: Vec<String>,
    pub collection_group: Vec<String>,
}

/// Derive `collections`, deduplicated segment `collection_tags`, and deepest `collection_group`.
pub fn collection_fields(collection_paths: &[String]) -> CollectionFields {
    let paths: Vec<String> = collection_paths
        .iter()
        .filter(|p| !p.is_empty())
        .cloned()
        .collect();
    let group = paths
        .iter()
        .max_by(|a, b| {
            a.matches('/')
                .count()
                .cmp(&b.matches('/').count())
                .then_with(|| a.len().cmp(&b.len()))
                .then_with(|| a.cmp(b))
        })
        .cloned();
    let mut tags = Vec::new();
    let mut seen = HashSet::new();
    for path in &paths {
        for seg in path.split('/').map(str::trim).filter(|s| !s.is_empty()) {
            if seen.insert(seg.to_string()) {
                tags.push(seg.to_string());
            }
        }
    }
    CollectionFields {
        collections: paths,
        collection_tags: tags,
        collection_group: group.into_iter().collect(),
    }
}

/// Extract a 4-digit year (`19xx` or `20xx`) from a date string.
pub fn extract_year(value: &str) -> Option<i32> {
    let bytes = value.as_bytes();
    if bytes.len() < 4 {
        return None;
    }
    for i in 0..=bytes.len() - 4 {
        let is_century = (bytes[i] == b'1' && bytes[i + 1] == b'9')
            || (bytes[i] == b'2' && bytes[i + 1] == b'0');
        if is_century && bytes[i + 2].is_ascii_digit() && bytes[i + 3].is_ascii_digit() {
            let prev_digit = i > 0 && bytes[i - 1].is_ascii_digit();
            let next_digit = i + 4 < bytes.len() && bytes[i + 4].is_ascii_digit();
            if !prev_digit && !next_digit {
                if let Ok(year) = value[i..i + 4].parse::<i32>() {
                    return Some(year);
                }
            }
        }
    }
    None
}

/// Extract a Better BibTeX `Citation Key:` line from a Zotero `extra` field.
pub fn extract_extra_citation_key(extra: &str) -> Option<String> {
    for line in extra.lines() {
        let trimmed = line.trim();
        if let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "citation key:") {
            let val = rest.trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

/// Extract a numeric `PMID:` from a Zotero `extra` field.
pub fn extract_pmid(extra: &str) -> Option<String> {
    for line in extra.lines() {
        let trimmed = line.trim();
        if let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "pmid:") {
            let digits: String = rest
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if !digits.is_empty() {
                return Some(digits);
            }
        }
    }
    None
}

/// Extract a `PMCID:` (`PMC...`) from a Zotero `extra` field.
pub fn extract_pmcid(extra: &str) -> Option<String> {
    for line in extra.lines() {
        let trimmed = line.trim();
        if let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "pmcid:") {
            let val = rest.trim_start();
            if let Some(after_pmc) = strip_ascii_prefix_ignore_case(val, "pmc") {
                let digits: String = after_pmc
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if !digits.is_empty() {
                    return Some(format!("PMC{digits}"));
                }
            }
        }
    }
    None
}

/// Extract an arXiv identifier from a Zotero `extra` field or URL.
pub fn extract_arxiv_id(extra: &str, url: Option<&str>) -> Option<String> {
    for line in extra.lines() {
        let trimmed = line.trim();
        if let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "arxiv:") {
            if let Some(id) = clean_arxiv_token(rest) {
                return Some(id);
            }
        }
    }
    for source in [Some(extra), url].into_iter().flatten() {
        let lower = source.to_ascii_lowercase();
        for marker in ["arxiv.org/abs/", "arxiv.org/pdf/"] {
            if let Some(idx) = lower.find(marker) {
                let rest = &source[idx + marker.len()..];
                if let Some(id) = clean_arxiv_token(rest) {
                    return Some(id);
                }
            }
        }
    }
    None
}

/// Fallback citation key matching `zotero_sqlite.py`: lowercase first-author surname + year, else item key.
pub fn fallback_citation_key(
    item_key: &str,
    creators: &[ZoteroCreator],
    year: Option<i32>,
) -> String {
    let first_last = creators
        .iter()
        .find(|c| c.creator_type == "author")
        .map(|c| {
            let raw = if !c.last_name.trim().is_empty() {
                c.last_name.as_str()
            } else {
                c.name.as_deref().unwrap_or("")
            };
            raw.chars()
                .filter(|ch| ch.is_ascii_alphanumeric())
                .collect::<String>()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    if !first_last.is_empty() {
        match year {
            Some(y) => format!("{first_last}{y}"),
            None => first_last,
        }
    } else {
        item_key.to_string()
    }
}

fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn clean_arxiv_token(raw: &str) -> Option<String> {
    let token = raw
        .trim_start()
        .split(|c: char| c.is_whitespace() || matches!(c, ']' | ')' | ',' | ';' | '"' | '\''))
        .next()
        .unwrap_or("");
    let stripped = token
        .strip_suffix(".pdf")
        .or_else(|| token.strip_suffix(".PDF"))
        .unwrap_or(token)
        .trim_end_matches('.');
    // Must contain at least one digit and only valid arXiv ID characters.
    if !stripped.is_empty()
        && stripped.bytes().any(|b| b.is_ascii_digit())
        && stripped
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'/'))
    {
        Some(stripped.to_string())
    } else {
        None
    }
}
