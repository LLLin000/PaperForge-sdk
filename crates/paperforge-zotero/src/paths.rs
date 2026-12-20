//! ADR-011 path normalization, hybrid main PDF selection, and wikilink formatting.
//!
//! Implements decisions D-01 through D-08 from `docs/ARCHITECTURE.md`:
//! - D-01: Normalize all attachment paths to `storage:KEY/filename.pdf` (or `absolute:<posix>`).
//! - D-02: Hybrid main PDF selection (lock -> title=="PDF" -> unique largest size -> shortest title -> first).
//! - D-03: Preserve `raw_path` alongside normalized representation.
//! - D-04: Extract 8-character Zotero storage key.
//! - D-05: Resolve symlinks/junctions before computing vault-relative paths.
//! - D-06: Track explicit [`PathError`] values.
//! - D-08: Emit Obsidian wikilinks with forward slashes exclusively (`[[relative/path/file.pdf]]`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::{AttachmentRole, PathError, ZoteroAttachment};

/// Result of normalizing a raw Zotero or Better BibTeX attachment path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NormalizedPath {
    /// Canonical path (`storage:KEY/file.pdf`, `attachments:rel/file.pdf`, or `absolute:<posix>`).
    pub normalized: String,
    /// Original un-normalized input string preserved for diagnostics (D-03).
    pub raw_path: String,
    /// Extracted 8-character Zotero storage key when pointing into Zotero storage (D-04).
    pub zotero_storage_key: String,
}

/// Normalize a raw BBT/Zotero attachment path (ADR-011 D-01, D-03, D-04).
///
/// Handles:
/// 1. Absolute Windows/POSIX paths (`D:\...\storage\8CHARKEY\file.pdf`, `/Users/.../storage/8CHARKEY/file.pdf`)
///    -> `storage:8CHARKEY/file.pdf`, or `absolute:<posix_path>` when outside storage.
/// 2. `storage:KEY/file.pdf` -> slash-normalized `storage:KEY/file.pdf`.
/// 3. `attachments:rel/file.pdf` -> slash-normalized `attachments:rel/file.pdf`.
/// 4. `absolute:...` -> slash-normalized `absolute:<posix_path>`.
/// 5. Bare relative `KEY/file.pdf` -> `storage:KEY/file.pdf`.
pub fn normalize_attachment_path(path: &str) -> NormalizedPath {
    let raw = path.trim();
    if raw.is_empty() {
        return NormalizedPath::default();
    }

    let raw_path = raw.to_string();

    // Format 2: Already has `storage:` prefix
    if let Some(after) = raw.strip_prefix("storage:") {
        let rel = after.trim_start_matches(['/', '\\']).replace('\\', "/");
        let storage_key = extract_first_segment(&rel);
        return NormalizedPath {
            normalized: format!("storage:{rel}"),
            raw_path,
            zotero_storage_key: storage_key,
        };
    }

    // Format 2b: Linked-attachment base-dir prefix (`attachments:`)
    if let Some(after) = raw.strip_prefix("attachments:") {
        let rel = after.replace('\\', "/").trim_start_matches('/').to_string();
        return NormalizedPath {
            normalized: format!("attachments:{rel}"),
            raw_path,
            zotero_storage_key: String::new(),
        };
    }

    // Format 2c: Explicit `absolute:` prefix
    if let Some(after) = raw.strip_prefix("absolute:") {
        let posix = strip_verbatim_prefix(after.trim()).replace('\\', "/");
        return NormalizedPath {
            normalized: format!("absolute:{posix}"),
            raw_path,
            zotero_storage_key: String::new(),
        };
    }

    // Format 1: Absolute Windows or POSIX path
    if looks_absolute(raw) {
        let posix = strip_verbatim_prefix(raw).replace('\\', "/");
        if let Some((key, rel)) = extract_storage_key_and_file(&posix) {
            return NormalizedPath {
                normalized: format!("storage:{key}/{rel}"),
                raw_path,
                zotero_storage_key: key,
            };
        }
        return NormalizedPath {
            normalized: format!("absolute:{posix}"),
            raw_path,
            zotero_storage_key: String::new(),
        };
    }

    // Format 3: Bare relative path (`KEY/filename.pdf`)
    let norm = raw.replace('\\', "/");
    let storage_key = extract_first_segment(&norm);
    NormalizedPath {
        normalized: format!("storage:{norm}"),
        raw_path,
        zotero_storage_key: storage_key,
    }
}

/// Extract `(<8-char KEY>, <relative file path>)` from any `.../storage/<KEY>/<file>` path.
pub fn extract_storage_key_and_file(posix_path: &str) -> Option<(String, String)> {
    let lower = posix_path.to_ascii_lowercase();
    let needle = "/storage/";
    let mut search_from = 0usize;
    let mut last_match: Option<(String, String)> = None;
    while let Some(rel_idx) = lower[search_from..].find(needle) {
        let start = search_from + rel_idx + needle.len();
        let rest = &posix_path[start..];
        if let Some((key, file)) = rest.split_once('/') {
            if key.len() == 8 && key.bytes().all(|b| b.is_ascii_alphanumeric()) && !file.is_empty()
            {
                last_match = Some((key.to_string(), file.to_string()));
            }
        }
        search_from = start;
    }
    last_match
}

fn extract_first_segment(rel: &str) -> String {
    rel.split('/').next().unwrap_or("").to_string()
}

fn looks_absolute(raw: &str) -> bool {
    if raw.starts_with('/') || raw.starts_with("\\\\?\\") || raw.starts_with("//?/") {
        return true;
    }
    let bytes = raw.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Strip Windows extended-length verbatim prefixes (`\\?\` or `\\?\UNC\`).
pub fn strip_verbatim_prefix(raw: &str) -> String {
    if let Some(rest) = raw
        .strip_prefix("\\\\?\\UNC\\")
        .or_else(|| raw.strip_prefix("//?/UNC/"))
    {
        format!("//{rest}")
    } else if let Some(rest) = raw
        .strip_prefix("\\\\?\\")
        .or_else(|| raw.strip_prefix("//?/"))
    {
        rest.to_string()
    } else {
        raw.to_string()
    }
}

/// Convert any filesystem [`Path`] to a forward-slash string with verbatim prefixes stripped.
pub fn path_to_posix(path: &Path) -> String {
    strip_verbatim_prefix(&path.to_string_lossy()).replace('\\', "/")
}

/// Resolve symlinks/junctions when the path exists, falling back to lexical path otherwise.
pub fn canonicalize_lossy(path: &Path) -> PathBuf {
    match std::fs::canonicalize(path) {
        Ok(canon) => PathBuf::from(strip_verbatim_prefix(&canon.to_string_lossy())),
        Err(_) => path.to_path_buf(),
    }
}

/// Returns `true` if the attachment represents a PDF.
pub fn is_pdf_attachment(att: &ZoteroAttachment) -> bool {
    if att.content_type.eq_ignore_ascii_case("application/pdf") {
        return true;
    }
    att.content_type.is_empty() && att.path.to_ascii_lowercase().ends_with(".pdf")
}

/// Deterministic tie-break key: `(path, zotero_storage_key, key)`.
fn stable_key(att: &ZoteroAttachment) -> (&str, &str, &str) {
    (&att.path, &att.zotero_storage_key, &att.key)
}

fn find_locked_index(attachments: &[ZoteroAttachment], locked: Option<&str>) -> Option<usize> {
    let lock = locked?.trim();
    if lock.is_empty() {
        return None;
    }
    attachments.iter().position(|att| {
        is_pdf_attachment(att)
            && (att.path == lock || att.zotero_storage_key == lock || att.key == lock)
    })
}

/// Returns `true` when multiple PDFs lack a strong signal (unique `title == "PDF"` or unique largest size).
pub fn main_pdf_is_ambiguous(attachments: &[ZoteroAttachment], locked: Option<&str>) -> bool {
    let pdfs: Vec<&ZoteroAttachment> = attachments
        .iter()
        .filter(|a| is_pdf_attachment(a))
        .collect();
    if pdfs.len() < 2 || find_locked_index(attachments, locked).is_some() {
        return false;
    }
    if pdfs.iter().filter(|a| a.title == "PDF").count() == 1 {
        return false;
    }
    let mut sizes: Vec<u64> = pdfs.iter().map(|a| a.size).collect();
    sizes.sort_unstable_by(|a, b| b.cmp(a));
    !(sizes[0] > 0 && sizes[0] > sizes[1])
}

/// Selection outcome produced by [`assign_pdf_roles`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MainPdfSelection {
    pub main_index: Option<usize>,
    pub main_pdf_path: Option<String>,
    pub supplementary_paths: Vec<String>,
    pub selection_conflict: bool,
    pub locked_main_pdf: bool,
    pub path_error: Option<PathError>,
}

/// Apply ADR-011 D-02 hybrid main PDF selection to `attachments`, tagging each
/// attachment's [`AttachmentRole`] as `Main`, `Supplementary`, or `Other`.
pub fn assign_pdf_roles(
    attachments: &mut [ZoteroAttachment],
    locked: Option<&str>,
) -> MainPdfSelection {
    let pdf_indices: Vec<usize> = attachments
        .iter()
        .enumerate()
        .filter_map(|(i, a)| is_pdf_attachment(a).then_some(i))
        .collect();

    for att in attachments.iter_mut() {
        att.role = AttachmentRole::Other;
    }

    if pdf_indices.is_empty() {
        return MainPdfSelection {
            path_error: Some(PathError::NotFound),
            ..MainPdfSelection::default()
        };
    }

    // Priority 0: explicit lock
    let (main_idx, locked_used) = if let Some(idx) = find_locked_index(attachments, locked) {
        (idx, true)
    } else {
        // Priority 1: attachment title exactly equals "PDF"
        let titled_pdf: Vec<usize> = pdf_indices
            .iter()
            .copied()
            .filter(|&i| attachments[i].title == "PDF")
            .collect();
        if !titled_pdf.is_empty() {
            let pick = *titled_pdf
                .iter()
                .min_by_key(|&&i| stable_key(&attachments[i]))
                .expect("non-empty titled_pdf");
            (pick, false)
        } else {
            // Priority 2: unique largest file size (> 0)
            let mut by_size = pdf_indices.clone();
            by_size.sort_by(|&a, &b| {
                attachments[b]
                    .size
                    .cmp(&attachments[a].size)
                    .then_with(|| stable_key(&attachments[a]).cmp(&stable_key(&attachments[b])))
            });
            let first_size = attachments[by_size[0]].size;
            let unique_largest =
                first_size > 0 && (by_size.len() == 1 || first_size > attachments[by_size[1]].size);
            if unique_largest {
                (by_size[0], false)
            } else {
                // Priority 2b / 3: shortest title, then title, then stable identity key
                let pick = *pdf_indices
                    .iter()
                    .min_by(|&&a, &&b| {
                        let ta = &attachments[a].title;
                        let tb = &attachments[b].title;
                        ta.len()
                            .cmp(&tb.len())
                            .then_with(|| ta.cmp(tb))
                            .then_with(|| {
                                stable_key(&attachments[a]).cmp(&stable_key(&attachments[b]))
                            })
                    })
                    .expect("non-empty pdf_indices");
                (pick, false)
            }
        }
    };

    let selection_conflict = main_pdf_is_ambiguous(attachments, locked);
    let mut supplementary_paths = Vec::new();
    for &i in &pdf_indices {
        if i == main_idx {
            attachments[i].role = AttachmentRole::Main;
        } else {
            attachments[i].role = AttachmentRole::Supplementary;
            supplementary_paths.push(attachments[i].path.clone());
        }
    }

    MainPdfSelection {
        main_index: Some(main_idx),
        main_pdf_path: Some(attachments[main_idx].path.clone()),
        supplementary_paths,
        selection_conflict,
        locked_main_pdf: locked_used,
        path_error: None,
    }
}

/// Non-mutating helper returning `(main_pdf, supplementary_pdfs)` from an attachment slice.
pub fn identify_main_pdf<'a>(
    attachments: &'a [ZoteroAttachment],
    locked: Option<&str>,
) -> (Option<&'a ZoteroAttachment>, Vec<&'a ZoteroAttachment>) {
    let mut cloned = attachments.to_vec();
    let sel = assign_pdf_roles(&mut cloned, locked);
    let Some(main_idx) = sel.main_index else {
        return (None, Vec::new());
    };
    let main = &attachments[main_idx];
    let supplementary = attachments
        .iter()
        .enumerate()
        .filter(|(i, a)| *i != main_idx && is_pdf_attachment(a))
        .map(|(_, a)| a)
        .collect();
    (Some(main), supplementary)
}

/// Lookup helper for explicit main-PDF locks keyed by item key.
pub fn lock_for_item<'a>(locks: &'a HashMap<String, String>, item_key: &str) -> Option<&'a str> {
    locks
        .get(item_key)
        .map(String::as_str)
        .filter(|s| !s.is_empty())
}

/// Resolve a path against `vault_dir`, optionally canonicalizing symlinks/junctions (ADR-011 D-05).
pub fn absolutize_vault_path(vault_dir: &Path, path: &str, resolve_junction: bool) -> PathBuf {
    let mut text = path.trim();
    if let Some(after) = text.strip_prefix("absolute:") {
        text = after.trim();
    }
    if text.is_empty() {
        return PathBuf::new();
    }
    let candidate = Path::new(text);
    let base = if candidate.is_absolute() || looks_absolute(text) {
        candidate.to_path_buf()
    } else {
        canonicalize_lossy(&vault_dir.join(text.replace('/', std::path::MAIN_SEPARATOR_STR)))
    };
    if resolve_junction {
        canonicalize_lossy(&base)
    } else {
        base
    }
}

/// Format a path as a forward-slash Obsidian wikilink relative to `vault_dir` (ADR-011 D-08).
pub fn obsidian_wikilink_for_path(vault_dir: &Path, path: &str) -> String {
    let absolute = absolutize_vault_path(vault_dir, path, true);
    if absolute.as_os_str().is_empty() {
        return String::new();
    }
    let vault_canon = canonicalize_lossy(vault_dir);
    let abs_posix = path_to_posix(&absolute);
    if let Some(rel) = relative_posix(&absolute, &vault_canon) {
        return format!("[[{rel}]]");
    }
    format!("[[{abs_posix}]]")
}

/// Format a Zotero/BBT PDF locator as a vault-relative forward-slash Obsidian wikilink (ADR-011 D-05, D-08).
///
/// Supports `storage:KEY/file.pdf`, `attachments:rel/file.pdf`, `absolute:...`,
/// absolute OS paths, and vault-relative paths, routing external Zotero paths
/// through an in-vault symlink/junction (`.paperforge/Zotero`, `System/Zotero`,
/// or `zotero_dir` if inside `vault_dir`).
pub fn obsidian_wikilink_for_pdf(
    pdf_path: &str,
    vault_dir: &Path,
    zotero_dir: Option<&Path>,
    base_attachment_dir: Option<&Path>,
) -> String {
    let mut text = pdf_path.trim();
    if let Some(after) = text.strip_prefix("absolute:") {
        text = after.trim();
    }
    if text.is_empty() {
        return String::new();
    }

    let absolute_path = if let Some(after) = text.strip_prefix("storage:") {
        let Some(zdir) = zotero_dir else {
            return String::new();
        };
        let rel = after.replace('\\', "/").trim_start_matches('/').to_string();
        zdir.join("storage")
            .join(rel.replace('/', std::path::MAIN_SEPARATOR_STR))
    } else if let Some(after) = text.strip_prefix("attachments:") {
        let rel = after.replace('\\', "/").trim_start_matches('/').to_string();
        if rel.is_empty() {
            return String::new();
        }
        let base = base_attachment_dir
            .map(Path::to_path_buf)
            .or_else(|| crate::discover::read_zotero_base_attachment_path(zotero_dir));
        let Some(base_dir) = base else {
            return String::new();
        };
        base_dir.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR))
    } else {
        absolutize_vault_path(vault_dir, text, true)
    };

    if absolute_path.as_os_str().is_empty() {
        return String::new();
    }

    // 1. Direct vault-relative check (lexical, then canonicalized).
    if let Some(rel) = relative_posix(&absolute_path, vault_dir) {
        return format!("[[{rel}]]");
    }
    let abs_canon = canonicalize_lossy(&absolute_path);
    let vault_canon = canonicalize_lossy(vault_dir);
    if let Some(rel) = relative_posix(&abs_canon, &vault_canon) {
        return format!("[[{rel}]]");
    }

    // 2. Route external paths through any Zotero junction/symlink inside the vault.
    let mut junction_candidates: Vec<PathBuf> = Vec::new();
    if let Some(zdir) = zotero_dir {
        junction_candidates.push(zdir.to_path_buf());
    }
    for sub in [".paperforge", "System"] {
        let cand = vault_dir.join(sub).join("Zotero");
        if !junction_candidates.contains(&cand) {
            junction_candidates.push(cand);
        }
    }
    for jcand in junction_candidates {
        let Some(jcand_rel) = relative_posix(&jcand, vault_dir)
            .or_else(|| relative_posix(&canonicalize_lossy(&jcand), &vault_canon))
        else {
            continue;
        };
        if !jcand.exists() {
            continue;
        }
        let real_zotero = canonicalize_lossy(&jcand);
        if real_zotero == jcand && !jcand.is_symlink() {
            // Still check canonical target if relative check passes for resolved absolute path.
            if let Some(rel_to_z) = relative_posix(&abs_canon, &real_zotero) {
                return format!("[[{jcand_rel}/{rel_to_z}]]");
            }
            continue;
        }
        if let Some(rel_to_z) = relative_posix(&absolute_path, &real_zotero)
            .or_else(|| relative_posix(&abs_canon, &real_zotero))
        {
            return format!("[[{jcand_rel}/{rel_to_z}]]");
        }
    }

    format!("[[{}]]", path_to_posix(&absolute_path))
}

fn relative_posix(path: &Path, base: &Path) -> Option<String> {
    let p = path_to_posix(path);
    let b = path_to_posix(base);
    let b_trimmed = b.trim_end_matches('/');
    if b_trimmed.is_empty() {
        return None;
    }
    let matched = if cfg!(windows) {
        p.len() > b_trimmed.len()
            && p.is_char_boundary(b_trimmed.len())
            && p[..b_trimmed.len()].eq_ignore_ascii_case(b_trimmed)
            && p.as_bytes().get(b_trimmed.len()) == Some(&b'/')
    } else {
        p.len() > b_trimmed.len()
            && p.starts_with(b_trimmed)
            && p.as_bytes().get(b_trimmed.len()) == Some(&b'/')
    };
    if matched {
        Some(p[b_trimmed.len() + 1..].to_string())
    } else if (cfg!(windows) && p.eq_ignore_ascii_case(b_trimmed))
        || (!cfg!(windows) && p == b_trimmed)
    {
        Some(String::new())
    } else {
        None
    }
}
