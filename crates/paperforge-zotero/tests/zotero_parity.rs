use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use paperforge_zotero::bbt::{detect_bbt_export_problem, load_bbt_json, parse_bbt_json_str};
use paperforge_zotero::discover::{
    detect_zotero_data_dir_with, parse_prefs_js_str, parse_profiles_ini_str,
    read_base_attachment_path_from_profiles,
};
use paperforge_zotero::paths::{
    assign_pdf_roles, identify_main_pdf, main_pdf_is_ambiguous, normalize_attachment_path,
    obsidian_wikilink_for_path, obsidian_wikilink_for_pdf,
};
use paperforge_zotero::sqlite::{
    list_collections, read_bib_items, read_library, read_library_from_snapshot, ZoteroSnapshot,
};
use paperforge_zotero::{
    collection_fields, extract_arxiv_id, extract_pmcid, extract_pmid, extract_year, AttachmentRole,
    LibraryOptions, PathError, ScopeMode, ZoteroAttachment, ZoteroError,
};
use rusqlite::Connection;

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "pf-zot-test-{prefix}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp test dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn create_full_zotero_schema(conn: &Connection) {
    conn.execute_batch(
        "
        CREATE TABLE libraries (libraryID INTEGER PRIMARY KEY, type TEXT NOT NULL);
        CREATE TABLE itemTypes (itemTypeID INTEGER PRIMARY KEY, typeName TEXT NOT NULL);
        CREATE TABLE fields (fieldID INTEGER PRIMARY KEY, fieldName TEXT NOT NULL);
        CREATE TABLE creatorTypes (creatorTypeID INTEGER PRIMARY KEY, creatorType TEXT NOT NULL);
        CREATE TABLE items (
            itemID INTEGER PRIMARY KEY,
            itemTypeID INTEGER NOT NULL,
            libraryID INTEGER NOT NULL DEFAULT 1,
            key TEXT NOT NULL
        );
        CREATE TABLE deletedItems (itemID INTEGER PRIMARY KEY);
        CREATE TABLE itemDataValues (valueID INTEGER PRIMARY KEY, value TEXT);
        CREATE TABLE itemData (itemID INTEGER NOT NULL, fieldID INTEGER NOT NULL, valueID INTEGER NOT NULL);
        CREATE TABLE creators (
            creatorID INTEGER PRIMARY KEY,
            firstName TEXT,
            lastName TEXT,
            fieldMode INTEGER DEFAULT 0
        );
        CREATE TABLE itemCreators (
            itemID INTEGER NOT NULL,
            creatorID INTEGER NOT NULL,
            creatorTypeID INTEGER NOT NULL,
            orderIndex INTEGER NOT NULL
        );
        CREATE TABLE collections (
            collectionID INTEGER PRIMARY KEY,
            collectionName TEXT NOT NULL,
            parentCollectionID INTEGER,
            libraryID INTEGER NOT NULL DEFAULT 1,
            key TEXT NOT NULL
        );
        CREATE TABLE deletedCollections (collectionID INTEGER PRIMARY KEY);
        CREATE TABLE collectionItems (collectionID INTEGER NOT NULL, itemID INTEGER NOT NULL);
        CREATE TABLE itemAttachments (
            itemID INTEGER PRIMARY KEY,
            parentItemID INTEGER,
            linkMode INTEGER,
            contentType TEXT,
            path TEXT
        );
        CREATE TABLE tags (tagID INTEGER PRIMARY KEY, name TEXT NOT NULL);
        CREATE TABLE itemTags (itemID INTEGER NOT NULL, tagID INTEGER NOT NULL);

        INSERT INTO libraries VALUES (1, 'user'), (2, 'group'), (3, 'feed');
        INSERT INTO itemTypes VALUES
            (1, 'journalArticle'),
            (2, 'conferencePaper'),
            (3, 'attachment'),
            (4, 'note'),
            (5, 'annotation');
        INSERT INTO creatorTypes VALUES (1, 'author'), (2, 'editor');
        INSERT INTO fields VALUES
            (1, 'title'),
            (2, 'abstractNote'),
            (3, 'publicationTitle'),
            (4, 'journalAbbreviation'),
            (5, 'ISSN'),
            (6, 'volume'),
            (7, 'issue'),
            (8, 'pages'),
            (9, 'url'),
            (10, 'date'),
            (11, 'DOI'),
            (12, 'extra'),
            (13, 'citationKey');
        ",
    )
    .expect("create zotero schema");
}

fn set_field(conn: &Connection, item_id: i64, field_id: i64, value_id: &mut i64, val: &str) {
    *value_id += 1;
    let vid = *value_id;
    conn.execute(
        "INSERT INTO itemDataValues (valueID, value) VALUES (?1, ?2)",
        (vid, val),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO itemData (itemID, fieldID, valueID) VALUES (?1, ?2, ?3)",
        (item_id, field_id, vid),
    )
    .unwrap();
}

fn build_fixture_zotero_dir(dir: &Path, use_wal: bool) {
    fs::create_dir_all(dir.join("storage").join("ATTMAIN1")).unwrap();
    fs::create_dir_all(dir.join("storage").join("ATTSUPP1")).unwrap();
    fs::write(
        dir.join("storage").join("ATTMAIN1").join("main.pdf"),
        vec![b'P'; 4096],
    )
    .unwrap();
    fs::write(
        dir.join("storage").join("ATTSUPP1").join("supp.pdf"),
        vec![b'S'; 8192],
    )
    .unwrap();

    let db_path = dir.join("zotero.sqlite");
    let conn = Connection::open(&db_path).unwrap();
    if use_wal {
        conn.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
    }
    create_full_zotero_schema(&conn);

    // Collections: Root (COLROOT1) -> Child (COLCHLD1) -> Leaf (COLLEAF1), plus deleted (COLDEL01) and group (COLGRP01).
    conn.execute_batch(
        "
        INSERT INTO collections VALUES
            (1, 'Radiology', NULL, 1, 'COLROOT1'),
            (2, 'CT', 1, 1, 'COLCHLD1'),
            (3, 'Lung', 2, 1, 'COLLEAF1'),
            (4, 'DeletedCol', NULL, 1, 'COLDEL01'),
            (5, 'GroupCol', NULL, 2, 'COLGRP01');
        INSERT INTO deletedCollections VALUES (4);
        ",
    )
    .unwrap();

    // Items:
    // 1 = rich paper (native citationKey omitted -> should pick up BBT citekey)
    // 2 = paper with Zotero 8 native citationKey + Extra fallback PMID/arXiv
    // 3 = paper with Extra Citation Key only
    // 4 = paper with no citekey -> AuthorYear fallback
    // 5 = deleted item (must be excluded)
    // 6 = note (must be excluded)
    // 7 = annotation (must be excluded)
    // 8 = group library item (must be excluded by default)
    // 9 = feed item (must be excluded by default)
    // 10, 11, 12 = attachments for item 1 (main PDF titled "PDF", larger supp PDF, non-PDF html)
    // 13 = deleted attachment for item 1 (must be excluded)
    // 14 = linked attachment for item 2
    conn.execute_batch(
        "
        INSERT INTO items VALUES
            (1, 1, 1, 'ITEMKEY1'),
            (2, 1, 1, 'ITEMKEY2'),
            (3, 2, 1, 'ITEMKEY3'),
            (4, 1, 1, 'ITEMKEY4'),
            (5, 1, 1, 'ITEMDEL1'),
            (6, 4, 1, 'ITEMNOT1'),
            (7, 5, 1, 'ITEMANN1'),
            (8, 1, 2, 'ITEMGRP1'),
            (9, 1, 3, 'ITEMFED1'),
            (10, 3, 1, 'ATTMAIN1'),
            (11, 3, 1, 'ATTSUPP1'),
            (12, 3, 1, 'ATTHTML1'),
            (13, 3, 1, 'ATTDEL01'),
            (14, 3, 1, 'ATTLNK01');
        INSERT INTO deletedItems VALUES (5), (13);
        INSERT INTO collectionItems VALUES
            (1, 1),
            (3, 1),
            (3, 2),
            (2, 3),
            (4, 4),
            (5, 8);
        INSERT INTO itemAttachments VALUES
            (10, 1, 0, 'application/pdf', 'storage:main.pdf'),
            (11, 1, 0, 'application/pdf', 'storage:supp.pdf'),
            (12, 1, 1, 'text/html', 'storage:snapshot.html'),
            (13, 1, 0, 'application/pdf', 'storage:deleted.pdf'),
            (14, 2, 2, 'application/pdf', 'attachments:radiology/linked.pdf');
        INSERT INTO creators VALUES
            (1, 'Alice', 'Smith', 0),
            (2, 'Bob', 'Jones', 0),
            (3, '', 'Consortium AI', 1),
            (4, 'Carol', 'Editor', 0);
        INSERT INTO itemCreators VALUES
            (1, 2, 1, 1),
            (1, 1, 1, 0),
            (1, 3, 1, 2),
            (1, 4, 2, 3),
            (4, 1, 1, 0);
        INSERT INTO tags VALUES (1, 'deep-learning'), (2, 'ct'), (3, 'screening');
        INSERT INTO itemTags VALUES (1, 1), (1, 2), (2, 3);
        ",
    )
    .unwrap();

    let mut vid = 0i64;
    set_field(&conn, 1, 1, &mut vid, "Deep Learning for Lung CT");
    set_field(&conn, 1, 2, &mut vid, "Comprehensive evaluation.");
    set_field(&conn, 1, 3, &mut vid, "Radiology");
    set_field(&conn, 1, 4, &mut vid, "Radiol.");
    set_field(&conn, 1, 5, &mut vid, "0033-8419");
    set_field(&conn, 1, 6, &mut vid, "310");
    set_field(&conn, 1, 7, &mut vid, "2");
    set_field(&conn, 1, 8, &mut vid, "e231001");
    set_field(&conn, 1, 9, &mut vid, "https://example.org/paper1");
    set_field(&conn, 1, 10, &mut vid, "2024-03-15");
    set_field(&conn, 1, 11, &mut vid, "10.1148/radiol.231001");
    set_field(
        &conn,
        1,
        12,
        &mut vid,
        "PMID: 38123456\nPMCID: PMC10987654\narXiv: 2401.12345v2",
    );
    // Attachment titles
    set_field(&conn, 10, 1, &mut vid, "PDF");
    set_field(&conn, 11, 1, &mut vid, "Supplementary Appendix");
    set_field(&conn, 12, 1, &mut vid, "Snapshot");

    // Item 2: Zotero 8 native citekey + arxiv in URL
    set_field(&conn, 2, 1, &mut vid, "Second Paper");
    set_field(
        &conn,
        2,
        9,
        &mut vid,
        "https://arxiv.org/pdf/2502.00001.pdf",
    );
    set_field(&conn, 2, 10, &mut vid, "February 2025");
    set_field(&conn, 2, 13, &mut vid, "native2025key");

    // Item 3: Extra citation key
    set_field(&conn, 3, 1, &mut vid, "Third Paper");
    set_field(&conn, 3, 10, &mut vid, "2022");
    set_field(
        &conn,
        3,
        12,
        &mut vid,
        "Citation Key: extra2022ck\nPMID: 999888",
    );

    // Item 4: AuthorYear fallback (Smith + 2021)
    set_field(&conn, 4, 1, &mut vid, "Unfiled Fallback Paper");
    set_field(&conn, 4, 10, &mut vid, "2021-11-01");

    // Better BibTeX sidecar DB
    let bbt_conn = Connection::open(dir.join("better-bibtex.sqlite")).unwrap();
    bbt_conn
        .execute_batch(
            "
            CREATE TABLE citationkey (itemKey TEXT PRIMARY KEY, citationKey TEXT NOT NULL);
            INSERT INTO citationkey VALUES ('ITEMKEY1', 'smithDeepLearning2024');
            INSERT INTO citationkey VALUES ('ITEMKEY2', 'shouldNotOverrideNative');
            ",
        )
        .unwrap();
}

#[test]
fn prefs_js_and_profiles_ini_discovery() {
    let sample = r#"
// Mozilla User Preferences
user_pref("extensions.zotero.dataDir", "D:\\Research\\Zotero Data");
user_pref("extensions.zotero.baseAttachmentPath", "/Users/alice/PDF \"Library\"");
user_pref("unrelated.pref", "ignored");
"#;
    let parsed = parse_prefs_js_str(sample);
    assert_eq!(
        parsed.get("extensions.zotero.dataDir").map(String::as_str),
        Some(r"D:\Research\Zotero Data")
    );
    assert_eq!(
        parsed
            .get("extensions.zotero.baseAttachmentPath")
            .map(String::as_str),
        Some(r#"/Users/alice/PDF "Library""#)
    );
    assert!(!parsed.contains_key("unrelated.pref"));

    let tmp = TempDir::new("discover");
    let root = tmp.path().join("profiles_root");
    let rel_prof = root.join("abc123.default");
    let abs_prof = tmp.path().join("abs_profile");
    let custom_data = tmp.path().join("custom_zotero");
    let linked_base = tmp.path().join("linked_pdfs");
    fs::create_dir_all(&rel_prof).unwrap();
    fs::create_dir_all(&abs_prof).unwrap();
    fs::create_dir_all(&custom_data).unwrap();
    fs::create_dir_all(&linked_base).unwrap();
    fs::write(custom_data.join("zotero.sqlite"), b"stub").unwrap();

    let ini = format!(
        "[General]\nStartWithLastProfile=1\n\n[Profile0]\nName=default\nIsRelative=1\nPath=abc123.default\n\n[Profile1]\nName=abs\nIsRelative=0\nPath={}\n\n[Profile2]\nName=missing\nIsRelative=1\nPath=nope\n",
        abs_prof.display()
    );
    let profiles = parse_profiles_ini_str(&ini, &root);
    assert_eq!(profiles, vec![rel_prof.clone(), abs_prof.clone()]);

    let data_escaped = custom_data.to_string_lossy().replace('\\', "\\\\");
    let base_escaped = linked_base.to_string_lossy().replace('\\', "\\\\");
    fs::write(
        rel_prof.join("prefs.js"),
        format!(
            "user_pref(\"extensions.zotero.dataDir\", \"{data_escaped}\");\nuser_pref(\"extensions.zotero.baseAttachmentPath\", \"{base_escaped}\");\n"
        ),
    )
    .unwrap();

    assert_eq!(
        detect_zotero_data_dir_with(&profiles, &[]),
        Some(custom_data.clone())
    );
    assert_eq!(
        read_base_attachment_path_from_profiles(&profiles, Some(&custom_data)),
        Some(linked_base)
    );

    // Fallback default directory when prefs.js has no match
    let fallback_dir = tmp.path().join("fallback_zotero");
    fs::create_dir_all(&fallback_dir).unwrap();
    fs::write(fallback_dir.join("zotero.sqlite"), b"stub").unwrap();
    assert_eq!(
        detect_zotero_data_dir_with(&[], std::slice::from_ref(&fallback_dir)),
        Some(fallback_dir)
    );
}

#[test]
fn adr011_path_normalization_and_hybrid_pdf_selection() {
    // Format 1: Windows absolute storage path
    let n1 = normalize_attachment_path(r"D:\Users\Lin\Zotero\storage\AB12CD34\paper.pdf");
    assert_eq!(n1.normalized, "storage:AB12CD34/paper.pdf");
    assert_eq!(n1.zotero_storage_key, "AB12CD34");
    assert_eq!(
        n1.raw_path,
        r"D:\Users\Lin\Zotero\storage\AB12CD34\paper.pdf"
    );

    // Format 1b: POSIX absolute storage path
    let n2 = normalize_attachment_path("/Users/alice/Zotero/Storage/zx98cv76/sub/doc.pdf");
    assert_eq!(n2.normalized, "storage:zx98cv76/sub/doc.pdf");
    assert_eq!(n2.zotero_storage_key, "zx98cv76");

    // Format 1c: Absolute path outside storage
    let n3 = normalize_attachment_path(r"E:\Papers\standalone.pdf");
    assert_eq!(n3.normalized, "absolute:E:/Papers/standalone.pdf");
    assert_eq!(n3.zotero_storage_key, "");

    // Format 2: storage: with backslashes
    let n4 = normalize_attachment_path(r"storage:\KEY12345\main.pdf");
    assert_eq!(n4.normalized, "storage:KEY12345/main.pdf");
    assert_eq!(n4.zotero_storage_key, "KEY12345");

    // Format 2b: attachments:
    let n5 = normalize_attachment_path(r"attachments:neuro\scan.pdf");
    assert_eq!(n5.normalized, "attachments:neuro/scan.pdf");
    assert_eq!(n5.zotero_storage_key, "");

    // Format 3: bare relative
    let n6 = normalize_attachment_path(r"QWERTY12\report.pdf");
    assert_eq!(n6.normalized, "storage:QWERTY12/report.pdf");
    assert_eq!(n6.zotero_storage_key, "QWERTY12");

    // D-02: Hybrid selection
    let mk = |key: &str, title: &str, path: &str, ctype: &str, size: u64| ZoteroAttachment {
        key: key.to_string(),
        title: title.to_string(),
        path: path.to_string(),
        raw_path: path.to_string(),
        zotero_storage_key: key.to_string(),
        content_type: ctype.to_string(),
        link_mode: 0,
        size,
        resolved_path: None,
        role: AttachmentRole::Other,
    };

    // Priority 1: title == "PDF" beats larger size
    let mut atts = vec![
        mk(
            "SUPP0001",
            "Supplement",
            "storage:SUPP0001/s.pdf",
            "application/pdf",
            9999,
        ),
        mk(
            "MAIN0001",
            "PDF",
            "storage:MAIN0001/m.pdf",
            "application/pdf",
            100,
        ),
        mk(
            "HTML0001",
            "Web",
            "storage:HTML0001/w.html",
            "text/html",
            50000,
        ),
    ];
    let sel = assign_pdf_roles(&mut atts, None);
    assert_eq!(sel.main_pdf_path.as_deref(), Some("storage:MAIN0001/m.pdf"));
    assert_eq!(sel.supplementary_paths, vec!["storage:SUPP0001/s.pdf"]);
    assert!(!sel.selection_conflict);
    assert_eq!(atts[0].role, AttachmentRole::Supplementary);
    assert_eq!(atts[1].role, AttachmentRole::Main);
    assert_eq!(atts[2].role, AttachmentRole::Other);

    // Priority 0: explicit lock overrides title == "PDF"
    let sel_lock = assign_pdf_roles(&mut atts, Some("SUPP0001"));
    assert_eq!(
        sel_lock.main_pdf_path.as_deref(),
        Some("storage:SUPP0001/s.pdf")
    );
    assert!(sel_lock.locked_main_pdf);

    // Priority 2: unique largest file size
    let sized = vec![
        mk(
            "A0000001",
            "Short",
            "storage:A0000001/a.pdf",
            "application/pdf",
            100,
        ),
        mk(
            "B0000001",
            "Much Longer Main Title",
            "storage:B0000001/b.pdf",
            "application/pdf",
            5000,
        ),
    ];
    let (main, supp) = identify_main_pdf(&sized, None);
    assert_eq!(main.unwrap().key, "B0000001");
    assert_eq!(supp.len(), 1);
    assert!(!main_pdf_is_ambiguous(&sized, None));

    // Priority 2b: equal sizes -> shortest title + ambiguous flag
    let tied = vec![
        mk(
            "C0000001",
            "Supplementary Data",
            "storage:C0000001/c.pdf",
            "application/pdf",
            100,
        ),
        mk(
            "D0000001",
            "Main",
            "storage:D0000001/d.pdf",
            "application/pdf",
            100,
        ),
    ];
    let (main_t, _) = identify_main_pdf(&tied, None);
    assert_eq!(main_t.unwrap().key, "D0000001");
    assert!(main_pdf_is_ambiguous(&tied, None));

    // No PDFs -> PathError::NotFound
    let mut no_pdfs = vec![mk("H1", "Web", "storage:H1/a.html", "text/html", 10)];
    let empty_sel = assign_pdf_roles(&mut no_pdfs, None);
    assert_eq!(empty_sel.path_error, Some(PathError::NotFound));

    // D-08: Wikilink formatting (forward slashes only)
    let tmp = TempDir::new("wikilink");
    let vault = tmp.path().join("Vault");
    let zdir = vault.join(".paperforge").join("Zotero");
    let pdf = zdir.join("storage").join("AB12CD34").join("paper.pdf");
    fs::create_dir_all(pdf.parent().unwrap()).unwrap();
    fs::write(&pdf, b"%PDF").unwrap();

    assert_eq!(
        obsidian_wikilink_for_pdf("storage:AB12CD34/paper.pdf", &vault, Some(&zdir), None),
        "[[.paperforge/Zotero/storage/AB12CD34/paper.pdf]]"
    );

    let linked_root = vault.join("PDFs");
    let linked_pdf = linked_root.join("sub").join("scan.pdf");
    fs::create_dir_all(linked_pdf.parent().unwrap()).unwrap();
    fs::write(&linked_pdf, b"%PDF").unwrap();
    assert_eq!(
        obsidian_wikilink_for_pdf(
            "attachments:sub/scan.pdf",
            &vault,
            Some(&zdir),
            Some(&linked_root)
        ),
        "[[PDFs/sub/scan.pdf]]"
    );
    assert_eq!(
        obsidian_wikilink_for_path(&vault, &format!("absolute:{}", pdf.display())),
        "[[.paperforge/Zotero/storage/AB12CD34/paper.pdf]]"
    );
}

#[test]
fn identifier_and_year_helpers() {
    assert_eq!(extract_year("2024-03-15"), Some(2024));
    assert_eq!(extract_year("March 2023"), Some(2023));
    assert_eq!(extract_year("1999"), Some(1999));
    assert_eq!(extract_year("n.d."), None);
    assert_eq!(extract_year("id=120249"), None);

    let extra = "Citation Key: abc2024\nPMID: 12345678\nPMCID: PMC8765432\narXiv: 2401.00001v1";
    assert_eq!(extract_pmid(extra).as_deref(), Some("12345678"));
    assert_eq!(extract_pmcid(extra).as_deref(), Some("PMC8765432"));
    assert_eq!(
        extract_arxiv_id(extra, None).as_deref(),
        Some("2401.00001v1")
    );
    assert_eq!(
        extract_arxiv_id("", Some("https://arxiv.org/abs/2310.11111")).as_deref(),
        Some("2310.11111")
    );

    let cf = collection_fields(&["Radiology".to_string(), "Radiology/CT/Lung".to_string()]);
    assert_eq!(cf.collection_tags, vec!["Radiology", "CT", "Lung"]);
    assert_eq!(cf.collection_group, vec!["Radiology/CT/Lung"]);
}

#[test]
fn sqlite_snapshot_extraction_scope_and_cleanup() {
    let tmp = TempDir::new("sqlite_full");
    build_fixture_zotero_dir(tmp.path(), false);

    // Confirm temp snapshot directory is cleaned up immediately after drop.
    let snap_dir = {
        let snap = ZoteroSnapshot::open(tmp.path()).expect("open snapshot");
        let td = snap.temp_dir().to_path_buf();
        assert!(td.is_dir());
        assert!(td.join("zotero.sqlite").is_file());
        assert!(td.join("better-bibtex.sqlite").is_file());
        // Strict read-only check: writes MUST fail.
        let write_err = snap
            .connection()
            .execute("INSERT INTO deletedItems VALUES (999)", []);
        assert!(write_err.is_err());
        td
    };
    assert!(
        !snap_dir.exists(),
        "RAII snapshot dir must be removed on drop"
    );

    // Collection listing
    let listing = list_collections(tmp.path(), None).expect("list collections");
    assert!(listing.found);
    assert_eq!(listing.total_papers, 4);
    assert_eq!(listing.collections.len(), 3); // DeletedCol & GroupCol excluded
    let root = listing
        .collections
        .iter()
        .find(|c| c.key == "COLROOT1")
        .unwrap();
    assert_eq!(root.direct_item_count, 1);
    assert_eq!(root.item_count, 3); // items 1, 2, 3 across subtree
    assert!(root.top_level);
    let leaf = listing
        .collections
        .iter()
        .find(|c| c.key == "COLLEAF1")
        .unwrap();
    assert_eq!(leaf.path, "Radiology/CT/Lung");

    // Scope errors
    let err_req = read_library(tmp.path(), &LibraryOptions::default()).unwrap_err();
    assert!(matches!(err_req, ZoteroError::ScopeRequired(_)));

    let err_inv = read_library(tmp.path(), &LibraryOptions::collections(["NOPE1234"])).unwrap_err();
    assert!(matches!(err_inv, ZoteroError::ScopeInvalid { .. }));

    // Scope by parent collection key includes descendants (items 1, 2, 3, excludes unfiled 4)
    let scoped = read_library(tmp.path(), &LibraryOptions::collections(["COLCHLD1"])).unwrap();
    assert_eq!(scoped.items.len(), 3);
    assert_eq!(scoped.total_papers, 4);

    // Scope by full path
    let leaf_scoped = read_library(
        tmp.path(),
        &LibraryOptions::collections(["Radiology/CT/Lung"]),
    )
    .unwrap();
    assert_eq!(leaf_scoped.items.len(), 2);

    // AllowAll reads all 4 personal library items
    let lib = read_library(tmp.path(), &LibraryOptions::allow_all()).unwrap();
    assert_eq!(lib.items.len(), 4);
    assert_eq!(lib.source, "zotero_sqlite");

    // Selected(["*"]) behaves identically to AllowAll
    let star_opts = LibraryOptions {
        scope: ScopeMode::Selected(vec!["*".to_string()]),
        ..LibraryOptions::default()
    };
    assert_eq!(read_library(tmp.path(), &star_opts).unwrap().items.len(), 4);

    // Item 1 verification
    let i1 = lib.items.iter().find(|i| i.key == "ITEMKEY1").unwrap();
    assert_eq!(i1.cite_key.as_deref(), Some("smithDeepLearning2024"));
    assert_eq!(i1.title, "Deep Learning for Lung CT");
    assert_eq!(
        i1.authors(),
        vec!["Alice Smith", "Bob Jones", "Consortium AI"]
    );
    assert_eq!(i1.editors(), vec!["Carol Editor"]);
    assert_eq!(i1.year, Some(2024));
    assert_eq!(i1.publication_title.as_deref(), Some("Radiology"));
    assert_eq!(i1.journal_abbreviation.as_deref(), Some("Radiol."));
    assert_eq!(i1.volume.as_deref(), Some("310"));
    assert_eq!(i1.issue.as_deref(), Some("2"));
    assert_eq!(i1.pages.as_deref(), Some("e231001"));
    assert_eq!(i1.doi.as_deref(), Some("10.1148/radiol.231001"));
    assert_eq!(i1.pmid.as_deref(), Some("38123456"));
    assert_eq!(i1.pmcid.as_deref(), Some("PMC10987654"));
    assert_eq!(i1.arxiv_id.as_deref(), Some("2401.12345v2"));
    assert_eq!(i1.tags, vec!["ct", "deep-learning"]);
    assert_eq!(i1.collections, vec!["Radiology/CT/Lung", "Radiology"]);
    assert_eq!(i1.main_pdf.as_deref(), Some("storage:ATTMAIN1/main.pdf"));
    assert_eq!(i1.supplementary, vec!["storage:ATTSUPP1/supp.pdf"]);
    assert_eq!(i1.attachments.len(), 3); // deleted attachment 13 excluded

    // BibItem conversion check
    let bib = i1.to_bib_item();
    assert_eq!(bib.item_key, "ITEMKEY1");
    assert_eq!(bib.cite_key.as_deref(), Some("smithDeepLearning2024"));
    assert_eq!(bib.venue.as_deref(), Some("Radiology"));
    assert_eq!(bib.pmid.as_deref(), Some("38123456"));
    assert_eq!(bib.arxiv_id.as_deref(), Some("2401.12345v2"));
    assert_eq!(bib.metadata["pmcid"], "PMC10987654");
    assert_eq!(bib.metadata["pdf_path"], "storage:ATTMAIN1/main.pdf");
    assert_eq!(bib.metadata["zotero_storage_key"], "ATTMAIN1");
    assert!(bib.attachments[0].to_string_lossy().ends_with("main.pdf"));

    // Citekey cascade checks
    let i2 = lib.items.iter().find(|i| i.key == "ITEMKEY2").unwrap();
    assert_eq!(i2.cite_key.as_deref(), Some("native2025key"));
    assert_eq!(i2.arxiv_id.as_deref(), Some("2502.00001"));
    let i3 = lib.items.iter().find(|i| i.key == "ITEMKEY3").unwrap();
    assert_eq!(i3.cite_key.as_deref(), Some("extra2022ck"));
    assert_eq!(i3.pmid.as_deref(), Some("999888"));
    let i4 = lib.items.iter().find(|i| i.key == "ITEMKEY4").unwrap();
    assert_eq!(i4.cite_key.as_deref(), Some("smith2021"));

    // Convenience API
    let bibs = read_bib_items(tmp.path(), &LibraryOptions::allow_all()).unwrap();
    assert_eq!(bibs.len(), 4);
}

#[test]
fn sqlite_snapshot_reads_live_uncheckpointed_wal_writer() {
    let tmp = TempDir::new("sqlite_wal");
    build_fixture_zotero_dir(tmp.path(), true);

    // Keep an active WAL writer open with a newly committed (uncheckpointed) row.
    let writer = Connection::open(tmp.path().join("zotero.sqlite")).unwrap();
    writer
        .execute_batch(
            "
            INSERT INTO items VALUES (100, 1, 1, 'LIVEWAL1');
            INSERT INTO itemDataValues VALUES (900, 'Live WAL Paper');
            INSERT INTO itemData VALUES (100, 1, 900);
            ",
        )
        .unwrap();

    // Snapshot while writer is still open!
    let snap = ZoteroSnapshot::open(tmp.path()).expect("snapshot live WAL DB");
    let lib = read_library_from_snapshot(&snap, tmp.path(), None, &LibraryOptions::allow_all())
        .expect("read live WAL snapshot");
    assert_eq!(lib.items.len(), 5);
    assert!(lib
        .items
        .iter()
        .any(|i| i.key == "LIVEWAL1" && i.title == "Live WAL Paper"));
    drop(snap);
    drop(writer);
}

#[test]
fn bbt_json_parser_and_csl_detection() {
    let bbt_json = r#"{
        "collections": {
            "COLROOT1": {"key": "COLROOT1", "name": "Radiology", "parent": "", "items": [1]},
            "COLCHLD1": {"key": "COLCHLD1", "name": "CT", "parent": "COLROOT1", "items": []},
            "COLLEAF1": {"key": "COLLEAF1", "name": "Lung", "parent": "COLCHLD1", "items": [1]}
        },
        "items": [
            {
                "itemID": 1,
                "key": "ITEMKEY1",
                "itemType": "journalArticle",
                "citationKey": "smithDeepLearning2024",
                "title": "Deep Learning for Lung CT",
                "creators": [
                    {"creatorType": "author", "firstName": "Alice", "lastName": "Smith"},
                    {"creatorType": "author", "firstName": "Bob", "lastName": "Jones"},
                    {"creatorType": "author", "name": "Consortium AI"},
                    {"creatorType": "editor", "firstName": "Carol", "lastName": "Editor"}
                ],
                "abstractNote": "Comprehensive evaluation.",
                "publicationTitle": "Radiology",
                "journalAbbreviation": "Radiol.",
                "ISSN": "0033-8419",
                "volume": "310",
                "issue": "2",
                "pages": "e231001",
                "url": "https://example.org/paper1",
                "date": "2024-03-15",
                "DOI": "10.1148/radiol.231001",
                "extra": "PMID: 38123456\nPMCID: PMC10987654\narXiv: 2401.12345v2",
                "tags": [{"tag": "deep-learning"}, "ct"],
                "collections": ["COLROOT1", "COLLEAF1"],
                "attachments": [
                    {"key": "ATTMAIN1", "title": "PDF", "path": "D:\\Zotero\\storage\\ATTMAIN1\\main.pdf", "contentType": "application/pdf", "size": 4096},
                    {"key": "ATTSUPP1", "title": "Supplementary Appendix", "path": "storage:ATTSUPP1/supp.pdf", "contentType": "application/pdf", "size": 8192}
                ]
            },
            {"itemID": 2, "key": "NOTE1", "itemType": "note", "title": "Ignore me"}
        ]
    }"#;

    let lib = parse_bbt_json_str(bbt_json, "library.json", &HashMap::new()).expect("parse BBT");
    assert_eq!(lib.source, "bbt_json");
    assert_eq!(lib.items.len(), 1);
    let i1 = &lib.items[0];
    assert_eq!(i1.cite_key.as_deref(), Some("smithDeepLearning2024"));
    assert_eq!(i1.main_pdf.as_deref(), Some("storage:ATTMAIN1/main.pdf"));
    assert_eq!(i1.supplementary, vec!["storage:ATTSUPP1/supp.pdf"]);
    assert_eq!(i1.tags, vec!["ct", "deep-learning"]);
    assert_eq!(i1.collections, vec!["Radiology/CT/Lung", "Radiology"]);
    assert_eq!(i1.to_bib_item().pmid.as_deref(), Some("38123456"));

    // Reject CSL JSON export
    let csl_json = r#"[{"id": "smith2024", "type": "article-journal", "title": "Oops"}]"#;
    let err = parse_bbt_json_str(csl_json, "csl.json", &HashMap::new()).unwrap_err();
    assert!(matches!(err, ZoteroError::InvalidExport(msg) if msg.contains("CSL JSON")));

    // File helper check
    let tmp = TempDir::new("bbt_file");
    let bbt_path = tmp.path().join("library.json");
    fs::write(&bbt_path, bbt_json).unwrap();
    assert!(detect_bbt_export_problem(&bbt_path).is_none());
    let loaded = load_bbt_json(&bbt_path, &HashMap::new()).unwrap();
    assert_eq!(loaded.items.len(), 1);
}
