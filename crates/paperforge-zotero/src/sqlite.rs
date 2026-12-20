//! Lock-free read-only Zotero SQLite snapshot reader (zero Better BibTeX requirement).
//!
//! Copies `zotero.sqlite` (+ `-wal` / `-shm` if present, plus optional
//! `better-bibtex.sqlite`) into an RAII-managed temporary directory using
//! double-checked stat verification and `PRAGMA quick_check`, then opens the
//! snapshot strictly read-only (`SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only = ON`)
//! so a running Zotero desktop instance is never locked or mutated.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};

use crate::discover::read_zotero_base_attachment_path;
use crate::paths::{assign_pdf_roles, lock_for_item, normalize_attachment_path};
use crate::{
    extract_arxiv_id, extract_extra_citation_key, extract_pmcid, extract_pmid, extract_year,
    fallback_citation_key, BibItem, LibraryOptions, ScopeMode, ZoteroAttachment, ZoteroCollection,
    ZoteroCreator, ZoteroError, ZoteroItem, ZoteroLibrary,
};

static SNAPSHOT_COUNTER: AtomicU64 = AtomicU64::new(0);

/// RAII temporary snapshot of `zotero.sqlite` (+ optional `better-bibtex.sqlite`).
///
/// The temporary directory and all snapshot copies are deleted automatically on
/// drop (including on panic or early error return).
pub struct ZoteroSnapshot {
    temp_dir: PathBuf,
    conn: Connection,
    bbt_conn: Option<Connection>,
}

impl ZoteroSnapshot {
    /// Create a consistent read-only snapshot from `zotero_dir`.
    pub fn open(zotero_dir: &Path) -> Result<Self, ZoteroError> {
        let src_db = zotero_dir.join("zotero.sqlite");
        if !src_db.is_file() {
            return Err(ZoteroError::NotFound(src_db));
        }

        let temp_dir = create_snapshot_temp_dir()?;
        let guard = TempDirGuard {
            path: temp_dir.clone(),
        };

        let snap_db = temp_dir.join("zotero.sqlite");
        copy_sqlite_consistent(&src_db, &snap_db)?;
        let conn = open_strict_ro(&snap_db)?;

        let bbt_src = zotero_dir.join("better-bibtex.sqlite");
        let bbt_conn = if bbt_src.is_file() {
            let bbt_snap = temp_dir.join("better-bibtex.sqlite");
            copy_sqlite_consistent(&bbt_src, &bbt_snap)
                .and_then(|()| open_strict_ro(&bbt_snap))
                .ok()
        } else {
            None
        };

        // Ownership transferred to ZoteroSnapshot::Drop.
        std::mem::forget(guard);
        Ok(Self {
            temp_dir,
            conn,
            bbt_conn,
        })
    }

    /// Path to the isolated RAII temporary snapshot directory.
    pub fn temp_dir(&self) -> &Path {
        &self.temp_dir
    }

    /// Strictly read-only connection to the snapshotted `zotero.sqlite`.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Optional strictly read-only connection to the snapshotted `better-bibtex.sqlite`.
    pub fn bbt_connection(&self) -> Option<&Connection> {
        self.bbt_conn.as_ref()
    }
}

impl Drop for ZoteroSnapshot {
    fn drop(&mut self) {
        // Close connections explicitly before removing temp files (required on Windows).
        let dummy = Connection::open_in_memory().ok();
        if let Some(d) = dummy {
            let old = std::mem::replace(&mut self.conn, d);
            drop(old);
        }
        drop(self.bbt_conn.take());
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Summary returned by [`list_collections`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionListing {
    pub found: bool,
    pub zotero_dir: PathBuf,
    pub total_papers: usize,
    pub collections: Vec<ZoteroCollection>,
}

/// List Zotero collections (hierarchy & direct/subtree item counts) without mutating Zotero.
pub fn list_collections(
    zotero_dir: &Path,
    library_ids: Option<&[i64]>,
) -> Result<CollectionListing, ZoteroError> {
    if !zotero_dir.join("zotero.sqlite").is_file() {
        return Ok(CollectionListing {
            found: false,
            zotero_dir: zotero_dir.to_path_buf(),
            total_papers: 0,
            collections: Vec::new(),
        });
    }
    let snap = ZoteroSnapshot::open(zotero_dir)?;
    list_collections_from_snapshot(&snap, zotero_dir, library_ids)
}

/// List Zotero collections from an already-open [`ZoteroSnapshot`].
pub fn list_collections_from_snapshot(
    snap: &ZoteroSnapshot,
    zotero_dir: &Path,
    library_ids: Option<&[i64]>,
) -> Result<CollectionListing, ZoteroError> {
    let conn = snap.connection();
    let has_deleted_items = table_exists(conn, "deletedItems")?;
    let has_deleted_cols = table_exists(conn, "deletedCollections")?;
    let target_libs = resolve_target_library_ids(conn, library_ids)?;
    let items_lib_clause = library_id_sql_clause("i.libraryID", target_libs.as_deref());
    let cols_lib_clause = if column_exists(conn, "collections", "libraryID")? {
        library_id_sql_clause("libraryID", target_libs.as_deref())
    } else {
        String::new()
    };
    let deleted_items_clause = if has_deleted_items {
        "AND i.itemID NOT IN (SELECT itemID FROM deletedItems)"
    } else {
        ""
    };
    let deleted_cols_clause = if has_deleted_cols {
        "AND collectionID NOT IN (SELECT collectionID FROM deletedCollections)"
    } else {
        ""
    };

    let total_sql = format!(
        "SELECT COUNT(*) FROM items i \
         JOIN itemTypes it ON i.itemTypeID = it.itemTypeID \
         WHERE it.typeName NOT IN ('attachment', 'note', 'annotation') \
         {items_lib_clause} {deleted_items_clause}"
    );
    let total_papers: usize = conn.query_row(&total_sql, [], |r| r.get::<_, i64>(0))? as usize;

    let raw_cols = load_raw_collections(conn, &cols_lib_clause, deleted_cols_clause)?;
    let mut direct_counts: HashMap<i64, HashSet<i64>> = raw_cols
        .by_id
        .keys()
        .map(|&id| (id, HashSet::new()))
        .collect();

    let ci_sql = format!(
        "SELECT ci.collectionID, ci.itemID \
         FROM collectionItems ci \
         JOIN items i ON ci.itemID = i.itemID \
         JOIN itemTypes it ON i.itemTypeID = it.itemTypeID \
         WHERE it.typeName NOT IN ('attachment', 'note', 'annotation') \
         {items_lib_clause} {deleted_items_clause}"
    );
    let mut stmt = conn.prepare(&ci_sql)?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
    for row in rows {
        let (cid, iid) = row?;
        if let Some(set) = direct_counts.get_mut(&cid) {
            set.insert(iid);
        }
    }

    let collections = build_collection_tree(&raw_cols, &direct_counts);
    Ok(CollectionListing {
        found: true,
        zotero_dir: zotero_dir.to_path_buf(),
        total_papers,
        collections,
    })
}

/// Read a Zotero library directly from a lock-free snapshot of `zotero.sqlite`.
pub fn read_library(
    zotero_dir: &Path,
    options: &LibraryOptions,
) -> Result<ZoteroLibrary, ZoteroError> {
    let base_att_dir = read_zotero_base_attachment_path(Some(zotero_dir));
    let snap = ZoteroSnapshot::open(zotero_dir)?;
    read_library_from_snapshot(&snap, zotero_dir, base_att_dir.as_deref(), options)
}

/// Read a Zotero library from an already-open [`ZoteroSnapshot`].
///
/// Passing `base_att_dir` avoids scanning OS profile directories during tests or benchmarks.
pub fn read_library_from_snapshot(
    snap: &ZoteroSnapshot,
    zotero_dir: &Path,
    base_att_dir: Option<&Path>,
    options: &LibraryOptions,
) -> Result<ZoteroLibrary, ZoteroError> {
    let conn = snap.connection();
    let has_deleted_items = table_exists(conn, "deletedItems")?;
    let has_deleted_cols = table_exists(conn, "deletedCollections")?;
    let has_item_tags = table_exists(conn, "itemTags")? && table_exists(conn, "tags")?;
    let target_libs = resolve_target_library_ids(conn, options.library_ids.as_deref())?;
    let items_lib_clause = library_id_sql_clause("i.libraryID", target_libs.as_deref());
    let cols_lib_clause = if column_exists(conn, "collections", "libraryID")? {
        library_id_sql_clause("libraryID", target_libs.as_deref())
    } else {
        String::new()
    };
    let deleted_cols_clause = if has_deleted_cols {
        "AND collectionID NOT IN (SELECT collectionID FROM deletedCollections)"
    } else {
        ""
    };
    let deleted_items_clause = if has_deleted_items {
        "AND i.itemID NOT IN (SELECT itemID FROM deletedItems)"
    } else {
        ""
    };
    let deleted_att_clause = if has_deleted_items {
        "AND ia.itemID NOT IN (SELECT itemID FROM deletedItems)"
    } else {
        ""
    };

    // 1. Collection hierarchy.
    let raw_cols = load_raw_collections(conn, &cols_lib_clause, deleted_cols_clause)?;

    // 2. Resolve collection scope strictly (matching ZoteroScopeRequiredError / ZoteroScopeInvalidError).
    let (use_all, scope_cids) = resolve_scope(&options.scope, &raw_cols)?;

    // 3. Better BibTeX citekeys if optional `better-bibtex.sqlite` exists.
    let mut bbt_ck_by_item_key: HashMap<String, String> = HashMap::new();
    if let Some(bbt_conn) = snap.bbt_connection() {
        if let Ok(mut stmt) = bbt_conn.prepare("SELECT itemKey, citationKey FROM citationkey") {
            if let Ok(rows) =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            {
                for row in rows.flatten() {
                    if !row.0.is_empty() && !row.1.is_empty() {
                        bbt_ck_by_item_key.insert(row.0, row.1);
                    }
                }
            }
        }
    }

    // 4. Collection membership.
    let mut direct_items_by_cid: HashMap<i64, HashSet<i64>> = raw_cols
        .by_id
        .keys()
        .map(|&id| (id, HashSet::new()))
        .collect();
    let mut item_to_col_keys: HashMap<i64, Vec<String>> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT collectionID, itemID FROM collectionItems")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows {
            let (cid, iid) = row?;
            if let Some(node) = raw_cols.by_id.get(&cid) {
                direct_items_by_cid.entry(cid).or_default().insert(iid);
                item_to_col_keys
                    .entry(iid)
                    .or_default()
                    .push(node.key.clone());
            }
        }
    }

    let allowed_item_ids: Option<HashSet<i64>> = if use_all {
        None
    } else {
        let mut set = HashSet::new();
        for cid in &scope_cids {
            if let Some(ids) = direct_items_by_cid.get(cid) {
                set.extend(ids.iter().copied());
            }
        }
        Some(set)
    };
    let allowed_col_keys: Option<HashSet<&str>> = if use_all {
        None
    } else {
        Some(
            scope_cids
                .iter()
                .filter_map(|cid| raw_cols.by_id.get(cid).map(|n| n.key.as_str()))
                .collect(),
        )
    };

    // 5. Non-deleted document items.
    struct DocRow {
        item_id: i64,
        key: String,
        item_type: String,
    }
    let docs_sql = format!(
        "SELECT i.itemID, i.key, it.typeName \
         FROM items i \
         JOIN itemTypes it ON i.itemTypeID = it.itemTypeID \
         WHERE it.typeName NOT IN ('attachment', 'note', 'annotation') \
         {items_lib_clause} {deleted_items_clause} \
         ORDER BY i.itemID"
    );
    let mut docs: Vec<DocRow> = Vec::new();
    let mut doc_index_by_id: HashMap<i64, usize> = HashMap::new();
    let mut total_papers = 0usize;
    {
        let mut stmt = conn.prepare(&docs_sql)?;
        let rows = stmt.query_map([], |r| {
            Ok(DocRow {
                item_id: r.get(0)?,
                key: r.get(1)?,
                item_type: r.get(2)?,
            })
        })?;
        for row in rows {
            let d = row?;
            total_papers += 1;
            if let Some(allowed) = allowed_item_ids.as_ref() {
                if !allowed.contains(&d.item_id) {
                    continue;
                }
            }
            let idx = docs.len();
            doc_index_by_id.insert(d.item_id, idx);
            docs.push(d);
        }
    }

    let n = docs.len();

    // 6. Bibliographic fields (single batched scan, no N+1).
    let mut fields_by_idx: Vec<ItemFields> = vec![ItemFields::default(); n];
    {
        let mut stmt = conn.prepare(
            "SELECT id.itemID, f.fieldName, idv.value \
             FROM itemData id \
             JOIN fields f ON id.fieldID = f.fieldID \
             JOIN itemDataValues idv ON id.valueID = idv.valueID \
             WHERE f.fieldName IN (\
                 'title', 'abstractNote', 'publicationTitle', 'journalAbbreviation', \
                 'ISSN', 'volume', 'issue', 'pages', 'url', 'date', 'DOI', 'extra', 'citationKey'\
             )",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        for row in rows {
            let (iid, fname, val_opt) = row?;
            let Some(&idx) = doc_index_by_id.get(&iid) else {
                continue;
            };
            let val = match val_opt {
                Some(v) if !v.is_empty() => v,
                _ => continue,
            };
            let slot = &mut fields_by_idx[idx];
            match fname.as_str() {
                "title" => slot.title = Some(val),
                "abstractNote" => slot.abstract_text = Some(val),
                "publicationTitle" => slot.publication_title = Some(val),
                "journalAbbreviation" => slot.journal_abbreviation = Some(val),
                "ISSN" => slot.issn = Some(val),
                "volume" => slot.volume = Some(val),
                "issue" => slot.issue = Some(val),
                "pages" => slot.pages = Some(val),
                "url" => slot.url = Some(val),
                "date" => slot.date = Some(val),
                "DOI" => slot.doi = Some(val),
                "extra" => slot.extra = Some(val),
                "citationKey" => slot.citation_key = Some(val),
                _ => {}
            }
        }
    }

    // 7. Ordered creators (authors, editors, etc.).
    let mut creators_by_idx: Vec<Vec<ZoteroCreator>> = vec![Vec::new(); n];
    {
        let mut stmt = conn.prepare(
            "SELECT ic.itemID, ct.creatorType, c.firstName, c.lastName, c.fieldMode \
             FROM itemCreators ic \
             JOIN creators c ON ic.creatorID = c.creatorID \
             JOIN creatorTypes ct ON ic.creatorTypeID = ct.creatorTypeID \
             ORDER BY ic.itemID, ic.orderIndex",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<i64>>(4)?,
            ))
        })?;
        for row in rows {
            let (iid, creator_type, first_opt, last_opt, fmode_opt) = row?;
            let Some(&idx) = doc_index_by_id.get(&iid) else {
                continue;
            };
            let first = first_opt.unwrap_or_default();
            let last = last_opt.unwrap_or_default();
            let fmode = fmode_opt.unwrap_or(0);
            if fmode == 1 && !last.is_empty() {
                creators_by_idx[idx].push(ZoteroCreator {
                    creator_type,
                    first_name: String::new(),
                    last_name: String::new(),
                    name: Some(last),
                });
            } else {
                creators_by_idx[idx].push(ZoteroCreator {
                    creator_type,
                    first_name: first,
                    last_name: last,
                    name: None,
                });
            }
        }
    }

    // 8. Tags (optional for minimal synthetic schemas).
    let mut tags_by_idx: Vec<BTreeSet<String>> = vec![BTreeSet::new(); n];
    if has_item_tags {
        let mut stmt = conn.prepare(
            "SELECT it.itemID, t.name \
             FROM itemTags it \
             JOIN tags t ON it.tagID = t.tagID",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (iid, tag) = row?;
            if let Some(&idx) = doc_index_by_id.get(&iid) {
                let trimmed = tag.trim();
                if !trimmed.is_empty() {
                    tags_by_idx[idx].insert(trimmed.to_string());
                }
            }
        }
    }

    // 9. Attachments (single scan + title map + disk size lookup when storage dir exists).
    let mut att_titles: HashMap<i64, String> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id.itemID, idv.value \
             FROM itemData id \
             JOIN fields f ON id.fieldID = f.fieldID \
             JOIN itemDataValues idv ON id.valueID = idv.valueID \
             WHERE f.fieldName = 'title' AND id.itemID IN (SELECT itemID FROM itemAttachments)",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        for row in rows {
            let (att_id, title_opt) = row?;
            if let Some(t) = title_opt {
                att_titles.insert(att_id, t);
            }
        }
    }

    let storage_root_exists = zotero_dir.join("storage").is_dir();
    let mut atts_by_idx: Vec<Vec<ZoteroAttachment>> = vec![Vec::new(); n];
    {
        let att_sql = format!(
            "SELECT ia.parentItemID, ia.itemID, i.key, ia.linkMode, ia.contentType, ia.path \
             FROM itemAttachments ia \
             JOIN items i ON ia.itemID = i.itemID \
             WHERE ia.parentItemID IS NOT NULL \
             {items_lib_clause} {deleted_att_clause}"
        );
        let mut stmt = conn.prepare(&att_sql)?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?;
        for row in rows {
            let (parent_id, att_id, att_key_opt, link_mode_opt, ctype_opt, raw_path_opt) = row?;
            let Some(&idx) = doc_index_by_id.get(&parent_id) else {
                continue;
            };
            let att_key = att_key_opt.unwrap_or_default();
            let link_mode = link_mode_opt.unwrap_or(0) as i32;
            let raw_path = raw_path_opt.unwrap_or_default();
            let (norm_source, resolved_path, byte_size) = resolve_sqlite_attachment_path(
                &raw_path,
                &att_key,
                link_mode,
                zotero_dir,
                base_att_dir,
                storage_root_exists,
            );
            if norm_source.is_empty() {
                continue;
            }
            let norm = normalize_attachment_path(&norm_source);
            let mut content_type = ctype_opt.unwrap_or_default();
            if content_type.is_empty() && norm.normalized.to_ascii_lowercase().ends_with(".pdf") {
                content_type = "application/pdf".to_string();
            }
            let title = att_titles.remove(&att_id).unwrap_or_else(|| {
                norm.normalized
                    .rsplit('/')
                    .next()
                    .unwrap_or(&norm.normalized)
                    .to_string()
            });
            let preserved_raw = if raw_path.trim().is_empty() {
                norm.raw_path
            } else {
                raw_path
            };
            atts_by_idx[idx].push(ZoteroAttachment {
                key: att_key,
                title,
                path: norm.normalized,
                raw_path: preserved_raw,
                zotero_storage_key: norm.zotero_storage_key,
                content_type,
                link_mode,
                size: byte_size,
                resolved_path,
                role: crate::AttachmentRole::Other,
            });
        }
    }

    // 10. Precompute full paths for collections & assemble items.
    let mut path_by_key: HashMap<String, String> = HashMap::with_capacity(raw_cols.by_id.len());
    for (&cid, node) in &raw_cols.by_id {
        path_by_key.insert(node.key.clone(), raw_cols.full_path(cid));
    }

    let collections = build_collection_tree(&raw_cols, &direct_items_by_cid);
    let mut items = Vec::with_capacity(n);
    for (idx, doc) in docs.into_iter().enumerate() {
        let mut flds = std::mem::take(&mut fields_by_idx[idx]);
        let creators = std::mem::take(&mut creators_by_idx[idx]);
        let tags: Vec<String> = std::mem::take(&mut tags_by_idx[idx]).into_iter().collect();
        let mut attachments = std::mem::take(&mut atts_by_idx[idx]);

        let year = flds.date.as_deref().and_then(extract_year);
        let extra_ref = flds.extra.as_deref().unwrap_or("");
        let cite_key = flds
            .citation_key
            .take()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| bbt_ck_by_item_key.get(&doc.key).cloned())
            .or_else(|| extract_extra_citation_key(extra_ref))
            .or_else(|| Some(fallback_citation_key(&doc.key, &creators, year)));

        let pmid = extract_pmid(extra_ref);
        let pmcid = extract_pmcid(extra_ref);
        let arxiv_id = extract_arxiv_id(extra_ref, flds.url.as_deref());

        let mut col_keys = item_to_col_keys.remove(&doc.item_id).unwrap_or_default();
        if let Some(allowed) = allowed_col_keys.as_ref() {
            col_keys.retain(|k| allowed.contains(k.as_str()));
        }
        col_keys.sort();
        col_keys.dedup();
        let mut col_paths: Vec<String> = col_keys
            .iter()
            .filter_map(|k| path_by_key.get(k).cloned())
            .collect();
        col_paths.sort_by(|a, b| {
            b.matches('/')
                .count()
                .cmp(&a.matches('/').count())
                .then_with(|| a.cmp(b))
        });
        col_paths.dedup();

        let lock = lock_for_item(&options.main_pdf_locks, &doc.key);
        let sel = assign_pdf_roles(&mut attachments, lock);

        let title = flds
            .title
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| doc.key.clone());

        items.push(ZoteroItem {
            item_id: Some(doc.item_id),
            key: doc.key,
            item_type: doc.item_type,
            cite_key,
            title,
            creators,
            abstract_text: flds.abstract_text,
            publication_title: flds.publication_title,
            journal_abbreviation: flds.journal_abbreviation,
            issn: flds.issn,
            volume: flds.volume,
            issue: flds.issue,
            pages: flds.pages,
            url: flds.url,
            date: flds.date,
            year,
            doi: flds.doi,
            pmid,
            pmcid,
            arxiv_id,
            extra: flds.extra,
            tags,
            collection_keys: col_keys,
            collections: col_paths,
            attachments,
            main_pdf: sel.main_pdf_path,
            supplementary: sel.supplementary_paths,
            pdf_selection_conflict: sel.selection_conflict,
            locked_main_pdf: sel.locked_main_pdf,
            path_error: sel.path_error,
        });
    }

    Ok(ZoteroLibrary {
        source: "zotero_sqlite".to_string(),
        zotero_dir: Some(zotero_dir.to_path_buf()),
        total_papers,
        collections,
        items,
    })
}

/// Convenience helper returning converted [`BibItem`] records directly.
pub fn read_bib_items(
    zotero_dir: &Path,
    options: &LibraryOptions,
) -> Result<Vec<BibItem>, ZoteroError> {
    Ok(read_library(zotero_dir, options)?.to_bib_items())
}

#[derive(Debug, Default, Clone)]
struct ItemFields {
    title: Option<String>,
    abstract_text: Option<String>,
    publication_title: Option<String>,
    journal_abbreviation: Option<String>,
    issn: Option<String>,
    volume: Option<String>,
    issue: Option<String>,
    pages: Option<String>,
    url: Option<String>,
    date: Option<String>,
    doi: Option<String>,
    extra: Option<String>,
    citation_key: Option<String>,
}

struct RawColNode {
    key: String,
    name: String,
    parent_id: Option<i64>,
}

struct RawCollections {
    by_id: HashMap<i64, RawColNode>,
    key_to_id: HashMap<String, i64>,
    children_map: HashMap<i64, Vec<i64>>,
}

impl RawCollections {
    fn full_path(&self, cid: i64) -> String {
        let mut parts = Vec::new();
        let mut seen = HashSet::new();
        let mut cur = Some(cid);
        while let Some(id) = cur {
            if !seen.insert(id) {
                break;
            }
            let Some(node) = self.by_id.get(&id) else {
                break;
            };
            parts.push(node.name.as_str());
            cur = node.parent_id.filter(|pid| self.by_id.contains_key(pid));
        }
        parts.reverse();
        parts.join("/")
    }

    fn descendants(&self, root_cid: i64) -> Vec<i64> {
        let mut out = Vec::new();
        let mut stack = vec![root_cid];
        let mut seen = HashSet::new();
        while let Some(cur) = stack.pop() {
            if !seen.insert(cur) || !self.by_id.contains_key(&cur) {
                continue;
            }
            out.push(cur);
            if let Some(kids) = self.children_map.get(&cur) {
                stack.extend(kids.iter().copied());
            }
        }
        out
    }
}

fn load_raw_collections(
    conn: &Connection,
    cols_lib_clause: &str,
    deleted_cols_clause: &str,
) -> Result<RawCollections, ZoteroError> {
    let sql = format!(
        "SELECT collectionID, key, collectionName, parentCollectionID \
         FROM collections \
         WHERE 1=1 {cols_lib_clause} {deleted_cols_clause} \
         ORDER BY collectionName COLLATE NOCASE"
    );
    let mut by_id = HashMap::new();
    let mut key_to_id = HashMap::new();
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<i64>>(3)?,
        ))
    })?;
    for row in rows {
        let (id, key, name, parent_id) = row?;
        key_to_id.insert(key.clone(), id);
        by_id.insert(
            id,
            RawColNode {
                key,
                name,
                parent_id,
            },
        );
    }
    let mut children_map: HashMap<i64, Vec<i64>> = HashMap::with_capacity(by_id.len());
    for (&id, node) in &by_id {
        if let Some(pid) = node.parent_id {
            if by_id.contains_key(&pid) {
                children_map.entry(pid).or_default().push(id);
            }
        }
    }
    Ok(RawCollections {
        by_id,
        key_to_id,
        children_map,
    })
}

fn build_collection_tree(
    raw: &RawCollections,
    direct_counts: &HashMap<i64, HashSet<i64>>,
) -> Vec<ZoteroCollection> {
    fn subtree_items(
        cid: i64,
        raw: &RawCollections,
        direct: &HashMap<i64, HashSet<i64>>,
        memo: &mut HashMap<i64, HashSet<i64>>,
        visiting: &mut HashSet<i64>,
    ) -> HashSet<i64> {
        if let Some(cached) = memo.get(&cid) {
            return cached.clone();
        }
        if !visiting.insert(cid) {
            return HashSet::new();
        }
        let mut s = direct.get(&cid).cloned().unwrap_or_default();
        if let Some(kids) = raw.children_map.get(&cid) {
            for &kid in kids {
                s.extend(subtree_items(kid, raw, direct, memo, visiting));
            }
        }
        visiting.remove(&cid);
        memo.insert(cid, s.clone());
        s
    }

    let mut memo = HashMap::new();
    let mut visiting = HashSet::new();
    let mut out = Vec::with_capacity(raw.by_id.len());
    for (&cid, node) in &raw.by_id {
        let parent_key = node
            .parent_id
            .and_then(|pid| raw.by_id.get(&pid).map(|p| p.key.clone()));
        let top_level = parent_key.is_none();
        let path = raw.full_path(cid);
        let direct_item_count = direct_counts.get(&cid).map_or(0, HashSet::len);
        let item_count = subtree_items(cid, raw, direct_counts, &mut memo, &mut visiting).len();
        out.push(ZoteroCollection {
            id: Some(cid),
            key: node.key.clone(),
            name: node.name.clone(),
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

fn resolve_scope(
    scope: &ScopeMode,
    raw: &RawCollections,
) -> Result<(bool, HashSet<i64>), ZoteroError> {
    let tokens: &[String] = match scope {
        ScopeMode::AllowAll => return Ok((true, HashSet::new())),
        ScopeMode::Selected(list) => list.as_slice(),
    };

    let cleaned: Vec<&str> = tokens
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if cleaned.is_empty() {
        return Err(ZoteroError::ScopeRequired(
            "Zotero sync scope is not configured; choose collections or explicitly authorize ScopeMode::AllowAll / [\"*\"]."
                .to_string(),
        ));
    }
    if cleaned == ["*"] {
        return Ok((true, HashSet::new()));
    }

    let mut name_to_cid: HashMap<&str, i64> = HashMap::with_capacity(raw.by_id.len());
    let mut path_to_cid: HashMap<String, i64> = HashMap::with_capacity(raw.by_id.len());
    for (&cid, node) in &raw.by_id {
        name_to_cid.insert(node.name.as_str(), cid);
        path_to_cid.insert(raw.full_path(cid), cid);
    }

    let mut root_cids = Vec::new();
    let mut missing = Vec::new();
    for tok in cleaned {
        if tok == "*" {
            continue;
        }
        if let Some(&cid) = raw.key_to_id.get(tok) {
            root_cids.push(cid);
        } else if let Some(&cid) = path_to_cid.get(tok) {
            root_cids.push(cid);
        } else if let Some(&cid) = name_to_cid.get(tok) {
            root_cids.push(cid);
        } else {
            missing.push(tok.to_string());
        }
    }

    if !missing.is_empty() || root_cids.is_empty() {
        let invalid_tokens = if !missing.is_empty() {
            missing
        } else {
            tokens.to_vec()
        };
        return Err(ZoteroError::ScopeInvalid { invalid_tokens });
    }

    let mut all_cids = HashSet::new();
    for root in root_cids {
        all_cids.extend(raw.descendants(root));
    }
    Ok((false, all_cids))
}

fn resolve_sqlite_attachment_path(
    raw_path: &str,
    att_key: &str,
    link_mode: i32,
    zotero_dir: &Path,
    base_att_dir: Option<&Path>,
    storage_root_exists: bool,
) -> (String, Option<PathBuf>, u64) {
    let raw = raw_path.trim();
    if let Some(after) = raw.strip_prefix("storage:") {
        let rel = after.replace('\\', "/").trim_start_matches('/').to_string();
        if !att_key.is_empty() {
            let prefix = format!("{att_key}/");
            let (norm, disk_rel) = if let Some(stripped) = rel.strip_prefix(&prefix) {
                (format!("storage:{rel}"), stripped)
            } else {
                (format!("storage:{att_key}/{rel}"), rel.as_str())
            };
            if storage_root_exists {
                let st_dir = zotero_dir.join("storage").join(att_key);
                let disk = st_dir.join(disk_rel.replace('/', std::path::MAIN_SEPARATOR_STR));
                if let Ok(meta) = fs::metadata(&disk) {
                    if meta.is_file() {
                        return (norm, Some(disk), meta.len());
                    }
                }
                if let Some((pdf_path, pdf_name, size)) = first_pdf_in_dir(&st_dir) {
                    return (
                        format!("storage:{att_key}/{pdf_name}"),
                        Some(pdf_path),
                        size,
                    );
                }
            }
            return (norm, None, 0);
        }
        return (format!("storage:{rel}"), None, 0);
    }

    if let Some(after) = raw.strip_prefix("attachments:") {
        let rel = after.replace('\\', "/").trim_start_matches('/').to_string();
        if let Some(base) = base_att_dir {
            let disk = base.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
            if let Ok(meta) = fs::metadata(&disk) {
                if meta.is_file() {
                    let s = disk.to_string_lossy().into_owned();
                    return (s, Some(disk), meta.len());
                }
            }
            return (disk.to_string_lossy().into_owned(), None, 0);
        }
        return (format!("attachments:{rel}"), None, 0);
    }

    if !raw.is_empty() {
        let cand = PathBuf::from(raw);
        if let Ok(meta) = fs::metadata(&cand) {
            if meta.is_file() {
                return (raw.to_string(), Some(cand), meta.len());
            }
        }
        return (raw.to_string(), None, 0);
    }

    if (link_mode == 0 || link_mode == 1) && !att_key.is_empty() && storage_root_exists {
        let st_dir = zotero_dir.join("storage").join(att_key);
        if let Some((pdf_path, pdf_name, size)) = first_pdf_in_dir(&st_dir) {
            return (
                format!("storage:{att_key}/{pdf_name}"),
                Some(pdf_path),
                size,
            );
        }
    }

    (String::new(), None, 0)
}

fn first_pdf_in_dir(dir: &Path) -> Option<(PathBuf, String, u64)> {
    let entries = fs::read_dir(dir).ok()?;
    let mut pdfs: Vec<(String, PathBuf, u64)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let meta = match entry.metadata() {
            Ok(m) if m.is_file() => m,
            _ => continue,
        };
        let is_pdf = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("pdf"))
            .unwrap_or(false);
        if is_pdf {
            let name = entry.file_name().to_string_lossy().into_owned();
            pdfs.push((name, path, meta.len()));
        }
    }
    pdfs.sort_by(|a, b| a.0.cmp(&b.0));
    pdfs.into_iter().next().map(|(n, p, s)| (p, n, s))
}

fn create_snapshot_temp_dir() -> Result<PathBuf, ZoteroError> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for _ in 0..16 {
        let seq = SNAPSHOT_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("pf-zot-snap-{pid}-{nanos}-{seq}"));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(ZoteroError::Io(e)),
        }
    }
    Err(ZoteroError::SnapshotFailed(
        "Failed to allocate unique temporary snapshot directory".to_string(),
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileSig {
    suffix: &'static str,
    len: u64,
    mtime: Option<SystemTime>,
}

fn stat_sqlite_group(db_path: &Path) -> Vec<FileSig> {
    let mut sig = Vec::with_capacity(3);
    for suffix in ["", "-wal", "-shm"] {
        let p = sidecar_path(db_path, suffix);
        if let Ok(meta) = fs::metadata(&p) {
            sig.push(FileSig {
                suffix,
                len: meta.len(),
                mtime: meta.modified().ok(),
            });
        }
    }
    sig
}

fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn copy_sqlite_consistent(src_db: &Path, dst_db: &Path) -> Result<(), ZoteroError> {
    let mut last_err = String::new();
    for attempt in 0..3 {
        let before = stat_sqlite_group(src_db);
        let mut copy_ok = true;
        for suffix in ["", "-wal", "-shm"] {
            let src = sidecar_path(src_db, suffix);
            let dst = sidecar_path(dst_db, suffix);
            if src.is_file() {
                if let Err(e) = fs::copy(&src, &dst) {
                    last_err = format!("copy {suffix}: {e}");
                    copy_ok = false;
                    break;
                }
            } else if dst.exists() {
                let _ = fs::remove_file(&dst);
            }
        }
        if copy_ok {
            let after = stat_sqlite_group(src_db);
            if before == after {
                match verify_snapshot(dst_db) {
                    Ok(()) => return Ok(()),
                    Err(e) => last_err = e.to_string(),
                }
            } else {
                last_err = "source database changed during snapshot copy".to_string();
            }
        }
        if attempt < 2 {
            thread::sleep(Duration::from_millis(50));
        }
    }
    Err(ZoteroError::SnapshotFailed(format!(
        "Failed to capture a consistent snapshot of {}: {last_err}",
        src_db.display()
    )))
}

fn verify_snapshot(snap_db: &Path) -> Result<(), ZoteroError> {
    // If a WAL sidecar exists without a SHM file, recover WAL strictly on the isolated temp copy
    // so subsequent strictly read-only open succeeds without touching the source DB.
    let wal_path = sidecar_path(snap_db, "-wal");
    let shm_path = sidecar_path(snap_db, "-shm");
    if wal_path.is_file() && !shm_path.is_file() {
        let rw = Connection::open_with_flags(
            snap_db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let _ = rw.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        drop(rw);
    }

    let conn = open_strict_ro(snap_db)?;
    let status: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if status.eq_ignore_ascii_case("ok") {
        Ok(())
    } else {
        Err(ZoteroError::SnapshotFailed(format!(
            "snapshot quick_check failed: {status}"
        )))
    }
}

fn open_strict_ro(snap_db: &Path) -> Result<Connection, ZoteroError> {
    let conn = Connection::open_with_flags(
        snap_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA temp_store = MEMORY;")?;
    Ok(conn)
}

fn table_exists(conn: &Connection, table_name: &str) -> Result<bool, ZoteroError> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1",
            [table_name],
            |r| r.get(0),
        )
        .ok();
    Ok(exists.is_some())
}

fn column_exists(
    conn: &Connection,
    table_name: &str,
    column_name: &str,
) -> Result<bool, ZoteroError> {
    let sql = format!("PRAGMA table_info({table_name})");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    for row in rows {
        if row? == column_name {
            return Ok(true);
        }
    }
    Ok(false)
}

fn resolve_target_library_ids(
    conn: &Connection,
    library_ids: Option<&[i64]>,
) -> Result<Option<Vec<i64>>, ZoteroError> {
    if !column_exists(conn, "items", "libraryID")? {
        return Ok(None);
    }
    if let Some(ids) = library_ids {
        return Ok(Some(ids.to_vec()));
    }
    if table_exists(conn, "libraries")? && column_exists(conn, "libraries", "type")? {
        let mut stmt =
            conn.prepare("SELECT libraryID FROM libraries WHERE type = 'user' ORDER BY libraryID")?;
        let user_ids: Vec<i64> = stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        if !user_ids.is_empty() {
            return Ok(Some(user_ids));
        }
        let mut stmt = conn.prepare(
            "SELECT libraryID FROM libraries WHERE type NOT IN ('feed', 'group') ORDER BY libraryID",
        )?;
        let other_ids: Vec<i64> = stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        if !other_ids.is_empty() {
            return Ok(Some(other_ids));
        }
    }
    Ok(Some(vec![1]))
}

fn library_id_sql_clause(column_expr: &str, target_lib_ids: Option<&[i64]>) -> String {
    match target_lib_ids {
        Some(ids) if !ids.is_empty() => {
            let joined = ids
                .iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            format!("AND {column_expr} IN ({joined})")
        }
        _ => String::new(),
    }
}
