//! Better BibTeX `library.json` parser mapping into the unified [`ZoteroLibrary`] model.
//!
//! Mirrors `paperforge/adapters/bbt.py` and `paperforge/adapters/collections.py`,
//! including CSL JSON mis-export detection, collection hierarchy path resolution,
//! ADR-011 path normalization, and hybrid main PDF selection.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde_json::{Map, Value};

use crate::paths::{assign_pdf_roles, lock_for_item, normalize_attachment_path};
use crate::{
    extract_arxiv_id, extract_extra_citation_key, extract_pmcid, extract_pmid, extract_year,
    fallback_citation_key, ZoteroAttachment, ZoteroCollection, ZoteroCreator, ZoteroError,
    ZoteroItem, ZoteroLibrary,
};

const NON_DOCUMENT_TYPES: &[&str] = &["attachment", "note", "annotation"];

/// Parent-resolved path lookup derived from a BBT `collections` map.
#[derive(Debug, Clone, Default)]
pub struct CollectionLookup {
    pub path_by_key: HashMap<String, String>,
    pub paths_by_item_id: HashMap<i64, Vec<String>>,
}

/// Build a parent-resolved collection path cache from a BBT JSON `collections` object.
pub fn build_collection_lookup(collections: &Map<String, Value>) -> CollectionLookup {
    let mut path_cache: HashMap<String, String> = HashMap::with_capacity(collections.len());

    fn path_for(
        key: &str,
        collections: &Map<String, Value>,
        cache: &mut HashMap<String, String>,
        visiting: &mut HashSet<String>,
    ) -> String {
        if let Some(cached) = cache.get(key) {
            return cached.clone();
        }
        if !visiting.insert(key.to_string()) {
            return String::new();
        }
        let full = if let Some(Value::Object(node)) = collections.get(key) {
            let name = str_field(node, "name");
            let parent = str_field(node, "parent");
            if !parent.is_empty() && collections.contains_key(&parent) {
                let parent_path = path_for(&parent, collections, cache, visiting);
                if parent_path.is_empty() {
                    name
                } else {
                    format!("{parent_path}/{name}")
                }
            } else {
                name
            }
        } else {
            String::new()
        };
        visiting.remove(key);
        cache.insert(key.to_string(), full.clone());
        full
    }

    let mut visiting = HashSet::new();
    let mut paths_by_item_id: HashMap<i64, Vec<String>> = HashMap::new();
    for (key, node_val) in collections {
        let full_path = path_for(key, collections, &mut path_cache, &mut visiting);
        if let Some(items) = node_val.get("items").and_then(Value::as_array) {
            for item_id_val in items {
                if let Some(item_id) = item_id_val.as_i64() {
                    paths_by_item_id
                        .entry(item_id)
                        .or_default()
                        .push(full_path.clone());
                }
            }
        }
    }

    CollectionLookup {
        path_by_key: path_cache,
        paths_by_item_id,
    }
}

/// Validate already-parsed JSON data without touching the filesystem.
///
/// Returns an actionable error string when `data` is CSL JSON or otherwise invalid.
pub fn check_bbt_export_data(data: &Value, filename: &str) -> Option<String> {
    if let Some(obj) = data.as_object() {
        if obj.get("items").and_then(Value::as_array).is_some() {
            return None;
        }
        return Some(format!(
            "Unsupported export format in {filename}: not a valid Better BibTeX JSON export (missing top-level 'items' array)."
        ));
    }

    if let Some(arr) = data.as_array() {
        if let Some(Value::Object(sample)) = arr.first() {
            let has_csl_shape = sample.contains_key("id") && sample.contains_key("type");
            let has_bbt_or_pf_shape = ["key", "itemKey", "itemType", "zotero_key"]
                .iter()
                .any(|k| sample.contains_key(*k));
            if has_csl_shape && !has_bbt_or_pf_shape {
                return Some(format!(
                    "{filename} is a CSL JSON export, not Better BibTeX JSON. \
                     In Zotero, install Better BibTeX, export as 'Better BibTeX JSON' \
                     (check 'Keep updated'), and save into the exports folder."
                ));
            }
        }
        return None;
    }

    Some(format!(
        "Unsupported export format in {filename}: not a valid Better BibTeX JSON export (missing top-level 'items' array)."
    ))
}

/// Return an actionable error message if `path` is not a valid BBT JSON export.
pub fn detect_bbt_export_problem(path: &Path) -> Option<String> {
    let fname = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(err) => return Some(format!("Invalid JSON in export file {fname}: {err}")),
    };
    let data: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(err) => return Some(format!("Invalid JSON in export file {fname}: {err}")),
    };
    check_bbt_export_data(&data, &fname)
}

/// Parse a Better BibTeX `library.json` file from disk into a unified [`ZoteroLibrary`].
pub fn load_bbt_json(
    path: &Path,
    main_pdf_locks: &HashMap<String, String>,
) -> Result<ZoteroLibrary, ZoteroError> {
    let fname = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    let text = fs::read_to_string(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ZoteroError::NotFound(path.to_path_buf())
        } else {
            ZoteroError::Io(e)
        }
    })?;
    parse_bbt_json_str(&text, &fname, main_pdf_locks)
}

/// Parse Better BibTeX `library.json` text into a unified [`ZoteroLibrary`].
pub fn parse_bbt_json_str(
    text: &str,
    source_name: &str,
    main_pdf_locks: &HashMap<String, String>,
) -> Result<ZoteroLibrary, ZoteroError> {
    let data: Value = serde_json::from_str(text)?;
    parse_bbt_value(&data, source_name, main_pdf_locks)
}

/// Parse an already-deserialized [`serde_json::Value`] representing a BBT JSON export.
pub fn parse_bbt_value(
    data: &Value,
    source_name: &str,
    main_pdf_locks: &HashMap<String, String>,
) -> Result<ZoteroLibrary, ZoteroError> {
    if let Some(problem) = check_bbt_export_data(data, source_name) {
        return Err(ZoteroError::InvalidExport(problem));
    }

    let (collections_map, raw_items) = match data {
        Value::Object(obj) => {
            let cols = obj
                .get("collections")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let items = obj
                .get("items")
                .and_then(Value::as_array)
                .map(|a| a.as_slice())
                .unwrap_or(&[]);
            (cols, items)
        }
        Value::Array(arr) => (Map::new(), arr.as_slice()),
        _ => unreachable!("check_bbt_export_data validated input"),
    };

    let lookup = build_collection_lookup(&collections_map);
    let collections = build_collection_list(&collections_map, &lookup);

    let mut items = Vec::with_capacity(raw_items.len());
    for raw in raw_items {
        let Some(obj) = raw.as_object() else {
            continue;
        };
        let item_type = str_field(obj, "itemType");
        if NON_DOCUMENT_TYPES.contains(&item_type.as_str()) {
            continue;
        }
        items.push(parse_item(obj, &lookup, main_pdf_locks));
    }

    let total_papers = items.len();
    Ok(ZoteroLibrary {
        source: "bbt_json".to_string(),
        zotero_dir: None,
        total_papers,
        collections,
        items,
    })
}

fn build_collection_list(
    collections_map: &Map<String, Value>,
    lookup: &CollectionLookup,
) -> Vec<ZoteroCollection> {
    let mut children_by_key: HashMap<String, Vec<String>> = HashMap::new();
    let mut direct_items_by_key: HashMap<String, HashSet<i64>> = HashMap::new();
    for (key, val) in collections_map {
        let parent = val
            .get("parent")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if !parent.is_empty() && collections_map.contains_key(&parent) {
            children_by_key.entry(parent).or_default().push(key.clone());
        }
        let set: HashSet<i64> = val
            .get("items")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        direct_items_by_key.insert(key.clone(), set);
    }

    fn collect_subtree(
        key: &str,
        direct: &HashMap<String, HashSet<i64>>,
        children: &HashMap<String, Vec<String>>,
        memo: &mut HashMap<String, HashSet<i64>>,
        visiting: &mut HashSet<String>,
    ) -> HashSet<i64> {
        if let Some(cached) = memo.get(key) {
            return cached.clone();
        }
        if !visiting.insert(key.to_string()) {
            return HashSet::new();
        }
        let mut s = direct.get(key).cloned().unwrap_or_default();
        if let Some(kids) = children.get(key) {
            for k in kids {
                s.extend(collect_subtree(k, direct, children, memo, visiting));
            }
        }
        visiting.remove(key);
        memo.insert(key.to_string(), s.clone());
        s
    }

    let mut memo = HashMap::new();
    let mut visiting = HashSet::new();
    let mut out = Vec::with_capacity(collections_map.len());
    for (key, val) in collections_map {
        let name = val
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let parent_raw = val
            .get("parent")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let parent_key = if !parent_raw.is_empty() && collections_map.contains_key(parent_raw) {
            Some(parent_raw.to_string())
        } else {
            None
        };
        let path = lookup
            .path_by_key
            .get(key)
            .cloned()
            .unwrap_or_else(|| name.clone());
        let direct_item_count = direct_items_by_key.get(key).map_or(0, HashSet::len);
        let item_count = collect_subtree(
            key,
            &direct_items_by_key,
            &children_by_key,
            &mut memo,
            &mut visiting,
        )
        .len();
        let top_level = parent_key.is_none();
        out.push(ZoteroCollection {
            id: None,
            key: key.clone(),
            name,
            parent_key,
            path,
            direct_item_count,
            item_count,
            top_level,
        });
    }
    out.sort_by_key(|a| a.path.to_lowercase());
    out
}

fn parse_item(
    obj: &Map<String, Value>,
    lookup: &CollectionLookup,
    main_pdf_locks: &HashMap<String, String>,
) -> ZoteroItem {
    let item_id = obj.get("itemID").and_then(Value::as_i64);
    let key = non_empty_str(obj, "key")
        .or_else(|| non_empty_str(obj, "itemKey"))
        .unwrap_or_default();
    let item_type = str_field(obj, "itemType");
    let extra = non_empty_str(obj, "extra");
    let url = non_empty_str(obj, "url");
    let date = non_empty_str(obj, "date");
    let year = date.as_deref().and_then(extract_year);

    let creators = obj
        .get("creators")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .map(|c| ZoteroCreator {
                    creator_type: str_field(c, "creatorType"),
                    first_name: str_field(c, "firstName"),
                    last_name: str_field(c, "lastName"),
                    name: non_empty_str(c, "name"),
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let cite_key = non_empty_str(obj, "citationKey")
        .or_else(|| extra.as_deref().and_then(extract_extra_citation_key))
        .or_else(|| {
            if key.is_empty() {
                None
            } else {
                Some(fallback_citation_key(&key, &creators, year))
            }
        });

    let pmid = non_empty_str(obj, "PMID").or_else(|| extra.as_deref().and_then(extract_pmid));
    let pmcid = non_empty_str(obj, "PMCID").or_else(|| extra.as_deref().and_then(extract_pmcid));
    let arxiv_id = non_empty_str(obj, "arXiv")
        .or_else(|| extract_arxiv_id(extra.as_deref().unwrap_or(""), url.as_deref()));

    let tags = obj
        .get("tags")
        .and_then(Value::as_array)
        .map(|arr| {
            let mut set = BTreeSet::new();
            for entry in arr {
                let tag = match entry {
                    Value::String(s) => s.trim(),
                    Value::Object(m) => m.get("tag").and_then(Value::as_str).unwrap_or("").trim(),
                    _ => "",
                };
                if !tag.is_empty() {
                    set.insert(tag.to_string());
                }
            }
            set.into_iter().collect()
        })
        .unwrap_or_default();

    let collection_keys: Vec<String> = obj
        .get("collections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let mut path_set: HashSet<String> = HashSet::new();
    for ckey in &collection_keys {
        let p = lookup
            .path_by_key
            .get(ckey)
            .cloned()
            .unwrap_or_else(|| ckey.clone());
        if !p.is_empty() {
            path_set.insert(p);
        }
    }
    if let Some(iid) = item_id {
        if let Some(paths) = lookup.paths_by_item_id.get(&iid) {
            for p in paths {
                if !p.is_empty() {
                    path_set.insert(p.clone());
                }
            }
        }
    }
    let mut collections: Vec<String> = path_set.into_iter().collect();
    collections.sort_by(|a, b| {
        b.matches('/')
            .count()
            .cmp(&a.matches('/').count())
            .then_with(|| a.cmp(b))
    });

    let mut attachments: Vec<ZoteroAttachment> = obj
        .get("attachments")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .map(|a| {
                    let raw = str_field(a, "path");
                    let norm = normalize_attachment_path(&raw);
                    let mut content_type = str_field(a, "contentType");
                    if content_type.is_empty()
                        && norm.normalized.to_ascii_lowercase().ends_with(".pdf")
                    {
                        content_type = "application/pdf".to_string();
                    }
                    let size = a.get("size").and_then(Value::as_u64).unwrap_or(0);
                    ZoteroAttachment {
                        key: non_empty_str(a, "key")
                            .or_else(|| non_empty_str(a, "itemKey"))
                            .unwrap_or_default(),
                        title: str_field(a, "title"),
                        path: norm.normalized,
                        raw_path: norm.raw_path,
                        zotero_storage_key: norm.zotero_storage_key,
                        content_type,
                        link_mode: a.get("linkMode").and_then(Value::as_i64).unwrap_or(0) as i32,
                        size,
                        resolved_path: None,
                        role: crate::AttachmentRole::Other,
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    let lock = lock_for_item(main_pdf_locks, &key);
    let sel = assign_pdf_roles(&mut attachments, lock);

    let title = non_empty_str(obj, "title").unwrap_or_else(|| key.clone());

    ZoteroItem {
        item_id,
        key,
        item_type,
        cite_key,
        title,
        creators,
        abstract_text: non_empty_str(obj, "abstractNote"),
        publication_title: non_empty_str(obj, "publicationTitle"),
        journal_abbreviation: non_empty_str(obj, "journalAbbreviation"),
        issn: non_empty_str(obj, "ISSN").or_else(|| non_empty_str(obj, "issn")),
        volume: non_empty_str(obj, "volume"),
        issue: non_empty_str(obj, "issue"),
        pages: non_empty_str(obj, "pages"),
        url,
        date,
        year,
        doi: non_empty_str(obj, "DOI").or_else(|| non_empty_str(obj, "doi")),
        pmid,
        pmcid,
        arxiv_id,
        extra,
        tags,
        collection_keys,
        collections,
        attachments,
        main_pdf: sel.main_pdf_path,
        supplementary: sel.supplementary_paths,
        pdf_selection_conflict: sel.selection_conflict,
        locked_main_pdf: sel.locked_main_pdf,
        path_error: sel.path_error,
    }
}

fn str_field(obj: &Map<String, Value>, key: &str) -> String {
    obj.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn non_empty_str(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}
