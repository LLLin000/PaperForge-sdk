use std::fs;
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use paperforge_zotero::sqlite::{read_library_from_snapshot, ZoteroSnapshot};
use paperforge_zotero::LibraryOptions;
use rusqlite::Connection;

#[test]
fn benchmark_5000_item_sqlite_snapshot() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir: PathBuf =
        std::env::temp_dir().join(format!("pf-zot-bench-5k-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create bench dir");

    let item_count: i64 = 5_000;
    {
        let conn = Connection::open(dir.join("zotero.sqlite")).expect("create bench db");
        conn.execute_batch(
            "
            PRAGMA synchronous = OFF;
            PRAGMA journal_mode = OFF;
            CREATE TABLE libraries (libraryID INTEGER PRIMARY KEY, type TEXT NOT NULL);
            CREATE TABLE itemTypes (itemTypeID INTEGER PRIMARY KEY, typeName TEXT NOT NULL);
            CREATE TABLE fields (fieldID INTEGER PRIMARY KEY, fieldName TEXT NOT NULL);
            CREATE TABLE creatorTypes (creatorTypeID INTEGER PRIMARY KEY, creatorType TEXT NOT NULL);
            CREATE TABLE items (itemID INTEGER PRIMARY KEY, itemTypeID INTEGER NOT NULL, libraryID INTEGER NOT NULL, key TEXT NOT NULL);
            CREATE TABLE deletedItems (itemID INTEGER PRIMARY KEY);
            CREATE TABLE itemDataValues (valueID INTEGER PRIMARY KEY, value TEXT);
            CREATE TABLE itemData (itemID INTEGER NOT NULL, fieldID INTEGER NOT NULL, valueID INTEGER NOT NULL);
            CREATE TABLE creators (creatorID INTEGER PRIMARY KEY, firstName TEXT, lastName TEXT, fieldMode INTEGER DEFAULT 0);
            CREATE TABLE itemCreators (itemID INTEGER NOT NULL, creatorID INTEGER NOT NULL, creatorTypeID INTEGER NOT NULL, orderIndex INTEGER NOT NULL);
            CREATE TABLE collections (collectionID INTEGER PRIMARY KEY, collectionName TEXT NOT NULL, parentCollectionID INTEGER, libraryID INTEGER NOT NULL, key TEXT NOT NULL);
            CREATE TABLE deletedCollections (collectionID INTEGER PRIMARY KEY);
            CREATE TABLE collectionItems (collectionID INTEGER NOT NULL, itemID INTEGER NOT NULL);
            CREATE TABLE itemAttachments (itemID INTEGER PRIMARY KEY, parentItemID INTEGER, linkMode INTEGER, contentType TEXT, path TEXT);
            CREATE TABLE tags (tagID INTEGER PRIMARY KEY, name TEXT NOT NULL);
            CREATE TABLE itemTags (itemID INTEGER NOT NULL, tagID INTEGER NOT NULL);

            INSERT INTO libraries VALUES (1, 'user');
            INSERT INTO itemTypes VALUES (1, 'journalArticle'), (2, 'attachment');
            INSERT INTO creatorTypes VALUES (1, 'author');
            INSERT INTO fields VALUES
                (1, 'title'), (2, 'abstractNote'), (3, 'publicationTitle'),
                (4, 'date'), (5, 'DOI'), (6, 'extra');
            INSERT INTO tags VALUES (1, 'ai'), (2, 'radiology'), (3, 'ct'), (4, 'mri');
            ",
        )
        .unwrap();

        let tx = conn.unchecked_transaction().unwrap();
        for c in 1..=25i64 {
            let parent: Option<i64> = if c > 5 { Some(((c - 1) % 5) + 1) } else { None };
            tx.execute(
                "INSERT INTO collections VALUES (?1, ?2, ?3, 1, ?4)",
                (c, format!("Collection {c}"), parent, format!("COL{c:05}")),
            )
            .unwrap();
        }
        for cr in 1..=200i64 {
            tx.execute(
                "INSERT INTO creators VALUES (?1, ?2, ?3, 0)",
                (cr, format!("First{cr}"), format!("Last{cr}")),
            )
            .unwrap();
        }

        let mut vid = 0i64;
        let mut att_id = item_count + 1;
        {
            let mut ins_item = tx
                .prepare("INSERT INTO items VALUES (?1, ?2, 1, ?3)")
                .unwrap();
            let mut ins_val = tx
                .prepare("INSERT INTO itemDataValues VALUES (?1, ?2)")
                .unwrap();
            let mut ins_data = tx
                .prepare("INSERT INTO itemData VALUES (?1, ?2, ?3)")
                .unwrap();
            let mut ins_cr = tx
                .prepare("INSERT INTO itemCreators VALUES (?1, ?2, 1, ?3)")
                .unwrap();
            let mut ins_ci = tx
                .prepare("INSERT INTO collectionItems VALUES (?1, ?2)")
                .unwrap();
            let mut ins_tag = tx.prepare("INSERT INTO itemTags VALUES (?1, ?2)").unwrap();
            let mut ins_att = tx
                .prepare("INSERT INTO itemAttachments VALUES (?1, ?2, 0, 'application/pdf', ?3)")
                .unwrap();

            for i in 1..=item_count {
                let key = format!("ITM{i:05}");
                ins_item.execute((i, 1, &key)).unwrap();

                let fields = [
                    (1, format!("Benchmark Medical AI Study Number {i}")),
                    (2, format!("Abstract body evaluating diagnostic performance across cohort {i} with sensitivity and specificity metrics.")),
                    (3, format!("Journal of Medical Imaging {}", (i % 10) + 1)),
                    (4, format!("{:04}-{:02}-15", 2000 + (i % 26), (i % 12) + 1)),
                    (5, format!("10.1000/pf.bench.{i}")),
                    (6, format!("PMID: {}\narXiv: 2401.{:05}", 30_000_000 + i, i % 99_999)),
                ];
                for (fid, val) in fields {
                    vid += 1;
                    ins_val.execute((vid, &val)).unwrap();
                    ins_data.execute((i, fid, vid)).unwrap();
                }

                for ord in 0..3i64 {
                    let cr_id = ((i + ord * 7) % 200) + 1;
                    ins_cr.execute((i, cr_id, ord)).unwrap();
                }
                ins_ci.execute(((i % 25) + 1, i)).unwrap();
                ins_tag.execute((i, (i % 4) + 1)).unwrap();
                ins_tag.execute((i, ((i + 1) % 4) + 1)).unwrap();

                // Main PDF + supplementary PDF
                let main_key = format!("M{:07}", i);
                let supp_key = format!("S{:07}", i);
                ins_item.execute((att_id, 2, &main_key)).unwrap();
                ins_att
                    .execute((att_id, i, format!("storage:{main_key}/paper_{i}.pdf")))
                    .unwrap();
                vid += 1;
                ins_val.execute((vid, "PDF")).unwrap();
                ins_data.execute((att_id, 1, vid)).unwrap();
                att_id += 1;

                ins_item.execute((att_id, 2, &supp_key)).unwrap();
                ins_att
                    .execute((att_id, i, format!("storage:{supp_key}/supp_{i}.pdf")))
                    .unwrap();
                vid += 1;
                ins_val.execute((vid, "Supplementary")).unwrap();
                ins_data.execute((att_id, 1, vid)).unwrap();
                att_id += 1;
            }
        }
        tx.commit().unwrap();

        let bbt = Connection::open(dir.join("better-bibtex.sqlite")).expect("create bench bbt");
        bbt.execute_batch(
            "CREATE TABLE citationkey (itemKey TEXT PRIMARY KEY, citationKey TEXT NOT NULL);",
        )
        .unwrap();
        let btx = bbt.unchecked_transaction().unwrap();
        {
            let mut ins = btx
                .prepare("INSERT INTO citationkey VALUES (?1, ?2)")
                .unwrap();
            for i in 1..=item_count {
                ins.execute((format!("ITM{i:05}"), format!("author{i}study2024")))
                    .unwrap();
            }
        }
        btx.commit().unwrap();
    }

    let t_total = Instant::now();
    let snap = ZoteroSnapshot::open(&dir).expect("open 5k snapshot");
    let t_snap = t_total.elapsed();

    let t_read_start = Instant::now();
    let lib = read_library_from_snapshot(&snap, &dir, None, &LibraryOptions::allow_all())
        .expect("read 5k library");
    let t_read = t_read_start.elapsed();

    let t_bib_start = Instant::now();
    let bibs = lib.to_bib_items();
    let t_bib = t_bib_start.elapsed();

    let total = t_total.elapsed();
    let _ = fs::remove_dir_all(&dir);

    assert_eq!(lib.items.len(), 5_000);
    assert_eq!(bibs.len(), 5_000);
    assert_eq!(
        lib.items[0].main_pdf.as_deref(),
        Some("storage:M0000001/paper_1.pdf")
    );
    assert_eq!(
        lib.items[0].supplementary,
        vec!["storage:S0000001/supp_1.pdf"]
    );
    assert_eq!(lib.items[0].cite_key.as_deref(), Some("author1study2024"));

    println!(
        "[paperforge-zotero bench] 5,000 items (10,000 attachments): snapshot={:.2}ms, read+normalize={:.2}ms, to_bib_items={:.2}ms, total={:.2}ms",
        t_snap.as_secs_f64() * 1000.0,
        t_read.as_secs_f64() * 1000.0,
        t_bib.as_secs_f64() * 1000.0,
        total.as_secs_f64() * 1000.0,
    );
}
