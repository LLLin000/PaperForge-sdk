use paperforge_ground::{
    append_events, compact_jsonl_if_needed, load_active_annotations_with_diagnostics,
    load_blocks_jsonl, load_inventory_json, load_protocol_sidecar, parse_inventory_value,
    AnnotationAuthor, AnnotationColor, AnnotationEvent, AnnotationIntent, AnnotationKind,
    AnnotationPatch, AnnotationRecord, AnnotationStyle, CharBox, DocumentBlock, DocumentIR,
    GroundBlock, GroundRequest, GroundStage, GroundStatus, GroundingHit, GroundingIndex, LineBox,
    ObjectEntry, ObjectKind, COMPACT_MIN_LINES, VALID_AUTHORS, VALID_COLORS, VALID_INTENTS,
    VALID_KINDS,
};
use serde_json::json;
use std::fs;
use std::time::Instant;

fn make_block(id: &str, page: u32, section: &str, bbox: [f64; 4], text: &str) -> GroundBlock {
    GroundBlock {
        block_id: id.into(),
        page,
        role: "body".into(),
        text: text.into(),
        bbox: Some(bbox),
        page_width: Some(1000.0),
        page_height: Some(1000.0),
        section_path: section.into(),
        section_title: String::new(),
        lines: Vec::new(),
        spans: Vec::new(),
    }
}

#[test]
fn stage1_locks_hinted_page_and_section_without_cross_page_drift() {
    let idx = GroundingIndex::build(
        vec![
            make_block(
                "1",
                1,
                "Introduction",
                [100.0, 100.0, 450.0, 180.0],
                "Diagnostic accuracy for pulmonary nodule detection remained high across external cohorts.",
            ),
            make_block(
                "2",
                4,
                "Results > External",
                [100.0, 300.0, 450.0, 380.0],
                "Diagnostic accuracy for pulmonary nodule detection remained high across external cohorts.",
            ),
        ],
        vec![],
    );

    let r1 = idx
        .ground(
            &GroundRequest::quote(
                "Diagnostic accuracy for pulmonary nodule detection remained high across external cohorts.",
            )
            .with_page_hint(4),
        )
        .unwrap();
    assert_eq!(r1.status, GroundStatus::Exact);
    assert_eq!(r1.stage, GroundStage::ExactSentence);
    assert_eq!(r1.page, 4);
    assert_eq!(r1.anchor_id, "p4_b2");

    let r2 = idx
        .ground(
            &GroundRequest::quote(
                "Diagnostic accuracy for pulmonary nodule detection remained high across external cohorts.",
            )
            .with_section_hint("introduction"),
        )
        .unwrap();
    assert_eq!(r2.page, 1);
    assert_eq!(r2.anchor_id, "p1_b1");
}

#[test]
fn stage2a_exact_multiline_splits_normalized_line_rects() {
    let line1 = "The prospective cohort enrolled 1,240 patients ";
    let line2 = "across seven tertiary academic medical centers ";
    let line3 = "between January 2021 and December 2024.";
    let full = format!("{line1}{line2}{line3}");

    let blk = GroundBlock {
        block_id: "b10".into(),
        page: 2,
        role: "body".into(),
        text: full,
        bbox: Some([100.0, 200.0, 500.0, 260.0]),
        page_width: Some(1000.0),
        page_height: Some(1000.0),
        section_path: "Methods > Cohort".into(),
        section_title: String::new(),
        lines: vec![
            LineBox {
                text: line1.into(),
                bbox: [100.0, 200.0, 500.0, 218.0],
                chars: vec![],
            },
            LineBox {
                text: line2.into(),
                bbox: [100.0, 221.0, 500.0, 239.0],
                chars: vec![],
            },
            LineBox {
                text: line3.into(),
                bbox: [100.0, 242.0, 480.0, 260.0],
                chars: vec![],
            },
        ],
        spans: vec![],
    };

    let idx = GroundingIndex::build(vec![blk], vec![]);
    let res = idx
        .ground(&GroundRequest::quote(
            "1,240 patients across seven tertiary academic medical centers between January",
        ))
        .unwrap();

    assert_eq!(res.status, GroundStatus::Exact);
    assert_eq!(res.stage, GroundStage::ExactSentence);
    assert_eq!(res.confidence, 1.0);
    assert_eq!(res.rects.len(), 3, "should split cleanly across 3 lines");
    // Line 1 starts partway across the line; line 2 spans full line; line 3 ends partway.
    assert!(res.rects[0][0] > 0.15 && res.rects[0][2] == 0.5);
    assert_eq!(res.rects[1], [0.1, 0.221, 0.5, 0.239]);
    assert_eq!(res.rects[2][0], 0.1);
    assert!(res.rects[2][2] < 0.35);
    for r in &res.rects {
        assert!(r.iter().all(|&v| (0.0..=1.0).contains(&v)));
    }
}

#[test]
fn stage2a_handles_hyphenation_greek_latex_ligatures_cjk_and_ocr_typos() {
    let idx = GroundingIndex::build(
        vec![
            make_block(
                "greek",
                2,
                "Methods",
                [80.0, 120.0, 460.0, 180.0],
                "Plasma concentration reached 50 μg/mL with ﬁnal statistical signiﬁcance $(p < 0.001)$ — “naïve” cohort.",
            ),
            make_block(
                "hyphen",
                3,
                "Results",
                [80.0, 220.0, 460.0, 280.0],
                "Multi\u{00ad}center\u{200b} validation demonstrated reproducible calibration across scanners.",
            ),
            make_block(
                "cjk",
                4,
                "摘要",
                [80.0, 320.0, 460.0, 380.0],
                "本研究提出了一种基于深度学习的肺结节自动检测与良恶性分级方法。",
            ),
            make_block(
                "typo",
                5,
                "Discussion",
                [80.0, 420.0, 460.0, 480.0],
                "External validation confirmed robust sensitivity and specificity across heterogeneous clinical workflows and imaging protocols.",
            ),
        ],
        vec![],
    );

    // Greek micro (µ vs μ), LaTeX delimiter unwrap, ligature fi, smart quotes, accent fold
    let r_greek = idx
        .ground(&GroundRequest::quote(
            "50 µg/mL with final statistical significance p < 0.001 naive cohort",
        ))
        .unwrap();
    assert_eq!(r_greek.page, 2);
    assert_eq!(r_greek.stage, GroundStage::ExactSentence);
    assert_eq!(r_greek.confidence, 1.0);

    // Soft hyphen + zero-width space
    let r_hyp = idx
        .ground(&GroundRequest::quote(
            "Multicenter validation demonstrated reproducible calibration",
        ))
        .unwrap();
    assert_eq!(r_hyp.page, 3);
    assert_eq!(r_hyp.stage, GroundStage::ExactSentence);
    assert_eq!(r_hyp.confidence, 1.0);

    // CJK bigram tokenization + exact match
    let r_cjk = idx
        .ground(&GroundRequest::quote("肺结节自动检测与良恶性分级"))
        .unwrap();
    assert_eq!(r_cjk.page, 4);
    assert_eq!(r_cjk.stage, GroundStage::ExactSentence);
    assert_eq!(r_cjk.confidence, 1.0);

    // OCR typos (substitutions/dropped chars) rescued by Stage 2a k-gram + banded DP
    let r_typo = idx
        .ground(&GroundRequest::quote(
            "External validatlon confirmed robust sensitivlty and speciflcity across heterogenous clinical workflows",
        ))
        .unwrap();
    assert_eq!(r_typo.page, 5);
    assert_eq!(r_typo.status, GroundStatus::Exact);
    assert_eq!(r_typo.stage, GroundStage::ExactSentence);
    assert!(r_typo.confidence >= 0.85, "got {}", r_typo.confidence);
}

#[test]
fn stage2b_rescues_quote_split_across_adjacent_columns_without_bridging_gutter() {
    let idx = GroundingIndex::build(
        vec![
            make_block(
                "left",
                6,
                "Results",
                [60.0, 700.0, 460.0, 880.0],
                "In the subgroup with early-stage adenocarcinoma, the deep learning model achieved an area under the receiver",
            ),
            make_block(
                "right",
                6,
                "Results",
                [520.0, 100.0, 920.0, 220.0],
                "operating characteristic curve of 0.96 with narrow confidence intervals across all participating institutions.",
            ),
        ],
        vec![],
    );

    let res = idx
        .ground(&GroundRequest::quote(
            "deep learning model achieved an area under the receiver operating characteristic curve of 0.96 with narrow confidence",
        ))
        .unwrap();

    assert_eq!(res.status, GroundStatus::Exact);
    assert_eq!(res.stage, GroundStage::ExactCrossColumn);
    assert_eq!(res.page, 6);
    assert_eq!(res.rects.len(), 2, "must emit separate rects per column");
    assert_eq!(res.rects[0], [0.06, 0.7, 0.46, 0.88]);
    assert_eq!(res.rects[1], [0.52, 0.1, 0.92, 0.22]);
    assert_eq!(res.block_bbox, Some([0.06, 0.1, 0.92, 0.88]));
}

#[test]
fn stage3_emits_honest_margin_fallback_and_scanned_page_hint_fallback() {
    // Low-alignment / corrupted formula block where Stage 1 locks on tokens but Stage 2a/2b fail
    let idx = GroundingIndex::build(
        vec![make_block(
            "formula",
            7,
            "Appendix",
            [120.0, 300.0, 500.0, 420.0],
            "calibration alpha beta gamma delta theta omega sigma lambda kappa mu rho tau phi psi",
        )],
        vec![],
    );

    let res = idx
        .ground(&GroundRequest::quote(
            "psi phi tau rho mu kappa lambda sigma alpha beta gamma delta theta omega completely missing suffix text here",
        ))
        .unwrap();
    assert_eq!(res.status, GroundStatus::MarginFallback);
    assert_eq!(res.stage, GroundStage::MarginFallback);
    assert_eq!(res.grounding_tier, "margin_fallback");
    assert_eq!(res.kind, "margin");
    assert_eq!(res.page, 7);
    assert_eq!(res.block_bbox, Some([0.12, 0.3, 0.5, 0.42]));
    // Margin bracket sits strictly to the left of block x0 (0.12)
    assert!(res.rects[0][0] < 0.12 && res.rects[0][2] < 0.12);
    assert_eq!(res.rects[0][1], 0.3);
    assert_eq!(res.rects[0][3], 0.42);
    assert!(res.confidence >= 0.55 && res.confidence < 1.0);

    // Pure scanned document with page_hint
    let empty_idx = GroundingIndex::build(vec![], vec![]);
    let scan_res = empty_idx
        .ground(&GroundRequest::quote("Scanned paragraph text").with_page_hint(3))
        .unwrap();
    assert_eq!(scan_res.stage, GroundStage::MarginFallback);
    assert_eq!(scan_res.page, 3);
    assert_eq!(scan_res.confidence, 0.2);

    // Strict mode returns Unmatched instead of margin fallback
    let strict_res = idx
        .ground(
            &GroundRequest::quote(
                "psi phi tau rho mu kappa lambda sigma alpha beta gamma delta theta omega completely missing suffix text here",
            )
            .with_strict_verify(true),
        )
        .unwrap();
    assert_eq!(strict_res.status, GroundStatus::Unmatched);
    assert_eq!(strict_res.stage, GroundStage::Unmatched);
}

#[test]
fn strict_verify_detects_ambiguous_duplicates_and_supports_anchor_disambiguation() {
    let dup = "Overall survival improved significantly in the intervention arm compared with standard care.";
    let idx = GroundingIndex::build(
        vec![
            make_block("1", 1, "Abstract", [80.0, 100.0, 480.0, 160.0], dup),
            make_block("2", 5, "Results", [80.0, 400.0, 480.0, 460.0], dup),
        ],
        vec![],
    );

    let ambig = idx
        .ground(&GroundRequest::quote(dup).with_strict_verify(true))
        .unwrap();
    assert_eq!(ambig.status, GroundStatus::Ambiguous);
    assert_eq!(ambig.stage, GroundStage::Ambiguous);
    assert_eq!(ambig.candidates.len(), 2);

    let disamb = idx
        .ground(&GroundRequest::anchor("p5_b2").with_strict_verify(true))
        .unwrap();
    assert_eq!(disamb.status, GroundStatus::Exact);
    assert_eq!(disamb.stage, GroundStage::ExactAnchorBlock);
    assert_eq!(disamb.page, 5);
}

#[test]
fn object_grounding_resolves_inventories_vnext_assets_and_caption_fallback() {
    let fig_json = json!({
        "matched_figures": [
            {
                "figure_id": "figure_001",
                "page": 3,
                "page_width": 1000.0,
                "page_height": 1000.0,
                "cluster_bbox": [80.0, 120.0, 920.0, 520.0],
                "caption_text": "Figure 1. Study workflow and cohort exclusion criteria.",
                "section_path": "Methods",
                "legend_block_id": "12",
                "asset_block_ids": ["11"],
                "confidence": 0.98
            },
            {
                "figure_number": 2,
                "page": 4,
                "page_width": 1000.0,
                "page_height": 1000.0,
                "matched_assets": [
                    { "page": 4, "bbox": [100.0, 100.0, 480.0, 400.0] },
                    { "page": 4, "bbox": [520.0, 100.0, 900.0, 400.0] }
                ],
                "caption_text": "Figure 2. ROC curves across external cohorts."
            }
        ]
    });
    let tbl_json = json!({
        "matched_tables": [
            {
                "table_id": "table_s2",
                "page": 9,
                "page_width": 1000.0,
                "page_height": 1000.0,
                "asset_bbox": [60.0, 150.0, 940.0, 620.0],
                "caption_text": "Table S2. Subgroup sensitivity analysis."
            }
        ]
    });

    let mut objs: Vec<ObjectEntry> = parse_inventory_value(&fig_json, ObjectKind::Figure);
    objs.extend(parse_inventory_value(&tbl_json, ObjectKind::Table));
    let blocks = vec![make_block(
        "cap3",
        6,
        "Results",
        [100.0, 700.0, 900.0, 760.0],
        "Table 3: Baseline demographic characteristics of enrolled patients.",
    )];
    let idx = GroundingIndex::build(blocks, objs);

    let f1 = idx.ground_object("Fig. 1", None).unwrap();
    assert_eq!(f1.stage, GroundStage::ExactObject);
    assert_eq!(f1.kind, "area");
    assert_eq!(f1.page, 3);
    assert_eq!(f1.rects, vec![[0.08, 0.12, 0.92, 0.52]]);

    let f2 = idx.ground_object("fig-2", None).unwrap();
    assert_eq!(f2.page, 4);
    assert_eq!(f2.rects, vec![[0.1, 0.1, 0.9, 0.4]]);

    let ts2 = idx.ground_object("Table S2", None).unwrap();
    assert_eq!(ts2.page, 9);
    assert_eq!(ts2.rects, vec![[0.06, 0.15, 0.94, 0.62]]);

    // Fallback to caption block when absent from inventory
    let t3 = idx.ground_object("tbl-3", None).unwrap();
    assert_eq!(t3.stage, GroundStage::ExactObject);
    assert_eq!(t3.page, 6);
    assert_eq!(t3.confidence, 0.9);
}

#[test]
fn retrieval_hit_grounding_handles_body_and_object_hits_and_skips_noise() {
    let mut header = make_block(
        "hdr",
        2,
        "",
        [0.0, 10.0, 1000.0, 40.0],
        "Journal Header 2026",
    );
    header.role = "header".into();
    let body = make_block(
        "b5",
        2,
        "Results",
        [100.0, 200.0, 500.0, 310.0],
        "Deep learning triage reduced median turnaround time from 45 minutes to 12 minutes in emergency departments.",
    );
    let idx = GroundingIndex::build(vec![header, body], vec![]);

    let hit = GroundingHit {
        paper_id: "P1".into(),
        unit_id: "u1".into(),
        source: "body".into(),
        text: "Deep learning triage reduced median turnaround time from 45 minutes to 12 minutes in emergency departments.".into(),
        page_span: vec![2, 2],
        ..GroundingHit::default()
    };
    let resolved = idx
        .resolve_hit_grounding(&hit, "turnaround time emergency")
        .expect("should ground body hit");
    assert_eq!(resolved.status, "resolved");
    assert_eq!(resolved.grounding_tier, "exact");
    assert_eq!(resolved.page, 2);
    assert_eq!(resolved.anchor_id, "p2:b5");
}

#[test]
fn document_ir_and_protocol_anchor_bridge_roundtrip() {
    let ir = DocumentIR {
        doc_id: "doc-42".into(),
        page_count: 1,
        blocks: vec![DocumentBlock {
            block_id: "b1".into(),
            page: 1,
            role: "body".into(),
            text: "Transformer encoders improved radiology report extraction F1 to 0.93.".into(),
            bbox: Some([0.1, 0.2, 0.85, 0.28]),
            section_path: vec!["Results".into()],
            ..DocumentBlock::default()
        }],
        ..DocumentIR::default()
    };
    let idx = GroundingIndex::from_document_ir(&ir);
    let res = idx
        .ground(&GroundRequest::quote(
            "improved radiology report extraction F1 to 0.93",
        ))
        .unwrap();
    let anchor = res.to_protocol_anchor(
        "a-1",
        &ir.doc_id,
        "improved radiology report extraction F1 to 0.93",
    );
    assert_eq!(anchor.doc_id, "doc-42");
    assert_eq!(anchor.page, 1);
    assert_eq!(anchor.block_id.as_deref(), Some("b1"));
    assert_eq!(anchor.method.as_deref(), Some("exact_sentence"));
    assert_eq!(anchor.bbox, Some([0.1, 0.2, 0.85, 0.28]));
}

#[test]
fn annotations_vocab_roundtrip_and_compaction() {
    assert_eq!(VALID_KINDS.len(), 10);
    assert_eq!(VALID_INTENTS.len(), 5);
    assert_eq!(VALID_COLORS.len(), 9);
    assert_eq!(VALID_AUTHORS.len(), 2);

    for k in VALID_KINDS {
        assert_eq!(AnnotationKind::parse(k).unwrap().as_str(), *k);
    }
    for i in VALID_INTENTS {
        assert_eq!(AnnotationIntent::parse(i).unwrap().as_str(), *i);
    }
    for c in VALID_COLORS {
        assert_eq!(AnnotationColor::parse(c).unwrap().as_str(), *c);
    }
    for a in VALID_AUTHORS {
        assert_eq!(AnnotationAuthor::parse(a).unwrap().as_str(), *a);
    }

    let dir = std::env::temp_dir().join(format!("pf_ground_compact_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("annotations.jsonl");

    let mut base = AnnotationRecord {
        ann_id: "ann_keep".into(),
        paper_id: "KEY".into(),
        page: 1,
        kind: AnnotationKind::Highlight,
        color: AnnotationColor::Yellow,
        intent: AnnotationIntent::Evidence,
        author: AnnotationAuthor::Agent,
        lens: "skeleton".into(),
        grounding_tier: "exact_sentence".into(),
        exact_text: "Kept quote".into(),
        comment: String::new(),
        tags: vec!["important".into()],
        rects: vec![[0.1, 0.2, 0.5, 0.25]],
        style: AnnotationStyle::default(),
        section_path: "Results".into(),
        block_id: "p1_b1".into(),
        figure_id: String::new(),
        crop_asset_rel: String::new(),
        embed_wikilink: String::new(),
        pdf_sha256: "deadbeef".into(),
        created_at: "2026-01-01T00:00:00+00:00".into(),
        updated_at: "2026-01-01T00:00:00+00:00".into(),
        batch_id: None,
        provenance_status: None,
    };
    base.validate_and_normalize().unwrap();

    let mut events = vec![AnnotationEvent::Add {
        ann_id: base.ann_id.clone(),
        record: Box::new(base),
    }];
    for i in 0..(COMPACT_MIN_LINES + 5) {
        events.push(AnnotationEvent::Update {
            ann_id: "ann_keep".into(),
            patch: Box::new(AnnotationPatch {
                comment: Some(format!("edit {i}")),
                ..AnnotationPatch::default()
            }),
            updated_at: Some(format!("2026-01-01T00:00:{:02}+00:00", i % 60)),
        });
    }
    append_events(&path, &events).unwrap();
    let compacted = compact_jsonl_if_needed(&path).unwrap();
    assert!(compacted);

    let (active, corrupt) = load_active_annotations_with_diagnostics(&path).unwrap();
    assert!(corrupt.is_empty());
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].comment, format!("edit {}", COMPACT_MIN_LINES + 4));

    let sidecar = load_protocol_sidecar(&path, "KEY", Some("deadbeef".into())).unwrap();
    assert_eq!(sidecar.anchors.len(), 1);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bench_1000_quotes_over_500_blocks() {
    let mut blocks = Vec::with_capacity(500);
    let mut quotes = Vec::with_capacity(1000);
    let vocab = [
        "cohort",
        "radiology",
        "sensitivity",
        "specificity",
        "calibration",
        "external",
        "validation",
        "pulmonary",
        "nodule",
        "segmentation",
        "transformer",
        "benchmark",
        "diagnostic",
        "accuracy",
        "biomarker",
        "survival",
        "hazard",
        "ratio",
        "confidence",
        "interval",
    ];
    for i in 0..500usize {
        let page = (i / 25) as u32 + 1;
        let col = if i % 2 == 0 { 60.0 } else { 520.0 };
        let y = 80.0 + ((i % 25) as f64) * 32.0;
        let w = |k: usize| vocab[(i * 7 + k * 3) % vocab.len()];
        let text = format!(
            "Block {i} reports {} {} analysis with {} {} metrics achieving {} {} and {} {} score {}μg/mL $(p < 0.00{} )$. \
             Additional {} {} findings in subgroup {} demonstrate consistent {} {} performance across multicenter sites.",
            w(0),
            w(1),
            w(2),
            w(3),
            w(4),
            w(5),
            w(6),
            w(7),
            (i % 90) + 10,
            (i % 9) + 1,
            w(8),
            w(9),
            i + 1000,
            w(10),
            w(11),
        );
        blocks.push(make_block(
            &format!("b{i}"),
            page,
            if i < 100 { "Methods" } else { "Results" },
            [col, y, col + 400.0, y + 28.0],
            &text,
        ));
    }

    for q in 0..1000usize {
        let b_idx = (q * 13) % 500;
        let w = |k: usize| vocab[(b_idx * 7 + k * 3) % vocab.len()];
        let quote = if q % 10 == 0 {
            // Slight OCR typo (10% fuzzy queries)
            format!(
                "Block {b_idx} reporls {} {} analyss with {} {} metrlcs",
                w(0),
                w(1),
                w(2),
                w(3)
            )
        } else if q % 5 == 0 {
            // Greek micro + LaTeX math normalization (20%)
            format!(
                "score {}µg/mL p < 0.00{} Additional {} {}",
                (b_idx % 90) + 10,
                (b_idx % 9) + 1,
                w(8),
                w(9)
            )
        } else {
            // Verbatim sentence slice (70%)
            format!(
                "Additional {} {} findings in subgroup {} demonstrate consistent {} {}",
                w(8),
                w(9),
                b_idx + 1000,
                w(10),
                w(11)
            )
        };
        quotes.push(GroundRequest::quote(quote));
    }

    let t_build = Instant::now();
    let idx = GroundingIndex::build(blocks, vec![]);
    let build_ms = t_build.elapsed().as_secs_f64() * 1000.0;

    let t_ground = Instant::now();
    let mut exact_hits = 0usize;
    for (qi, req) in quotes.iter().enumerate() {
        let res = idx.ground(req).unwrap();
        if res.status == GroundStatus::Exact {
            exact_hits += 1;
        } else {
            println!(
                "MISS q={qi} stage={:?} page={} anchor={} conf={} quote={:?}",
                res.stage, res.page, res.anchor_id, res.confidence, req.quote
            );
        }
    }
    let elapsed = t_ground.elapsed();
    let total_ms = elapsed.as_secs_f64() * 1000.0;
    let us_per_quote = elapsed.as_secs_f64() * 1_000_000.0 / quotes.len() as f64;

    println!(
        "[bench] 500 blocks index build: {build_ms:.2} ms | 1,000 quotes total: {total_ms:.2} ms | {us_per_quote:.2} us/quote | exact_hits: {exact_hits}/1000"
    );
    assert_eq!(exact_hits, 1000, "all 1000 quotes should ground accurately");
}

#[test]
fn loads_paperforge_ocr_rs_space_bbox_blocks_and_inventories() {
    let dir = std::env::temp_dir().join(format!("pf_ground_ocr_rs_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let derived = dir.join("derived");
    fs::create_dir_all(&derived).unwrap();

    // Exact wire shape emitted by paperforge-ocr-export::bundle::structured_block_rows
    let blocks_jsonl = [
        json!({
            "doc_id": "af2_full",
            "block_id": "b1",
            "page": 1,
            "text": "Journal Header — Preprint 2026 Figure 1. Distractor running header.",
            "bbox": { "x0": 0.05, "y0": 0.02, "x1": 0.95, "y1": 0.05, "space": "page_normalized" },
            "role": "page_header",
            "zone": "frontmatter",
            "reading_order": 0,
            "_object_owner_id": null,
            "_object_owner_family": null,
            "_object_association_reason": null,
            "_object_consumed": false,
            "heading_level": null,
            "confidence": 0.99
        }),
        json!({
            "doc_id": "af2_full",
            "block_id": "b2",
            "page": 1,
            "text": "AlphaFold predicts protein structures with atomic accuracy even where no similar structure is known.",
            "bbox": { "x0": 0.08, "y0": 0.14, "x1": 0.48, "y1": 0.24, "space": "page_normalized" },
            "role": "body_paragraph",
            "zone": "body",
            "reading_order": 1,
            "_object_owner_id": null,
            "_object_owner_family": null,
            "_object_association_reason": null,
            "_object_consumed": false,
            "heading_level": null,
            "confidence": 0.98
        }),
        json!({
            "doc_id": "af2_full",
            "block_id": "b3",
            "page": 2,
            "text": "Page 2 Footer",
            "bbox": { "x0": 0.4, "y0": 0.95, "x1": 0.6, "y1": 0.98, "space": "page_normalized" },
            "role": "page_footer",
            "zone": "body",
            "reading_order": 2,
            "_object_owner_id": null,
            "_object_owner_family": null,
            "_object_association_reason": null,
            "_object_consumed": false,
            "heading_level": null,
            "confidence": 0.99
        }),
        json!({
            "doc_id": "af2_full",
            "block_id": "b4",
            "page": 2,
            "text": "Watermark DRAFT",
            "bbox": { "x0": 0.2, "y0": 0.4, "x1": 0.8, "y1": 0.6, "space": "page_normalized" },
            "role": "watermark",
            "zone": "body",
            "reading_order": 3,
            "_object_owner_id": null,
            "_object_owner_family": null,
            "_object_association_reason": null,
            "_object_consumed": false,
            "heading_level": null,
            "confidence": 0.95
        }),
        // Legacy Python array bbox block mixed in the same file (pdf_user coords with page dims)
        json!({
            "block_id": "legacy_5",
            "page": 3,
            "role": "body",
            "text": "Legacy Python array bounding box compatibility remains completely intact.",
            "bbox": [100.0, 200.0, 500.0, 260.0],
            "page_width": 1000.0,
            "page_height": 1000.0,
            "section_path": ["Discussion"]
        }),
        // Malformed bbox line must be skipped without breaking valid lines
        json!({
            "block_id": "bad_bbox",
            "page": 1,
            "role": "body_paragraph",
            "text": "Should be skipped cleanly.",
            "bbox": { "x0": 0.1, "y0": 0.2 }
        }),
    ]
    .iter()
    .map(|v| serde_json::to_string(v).unwrap())
    .collect::<Vec<_>>()
    .join("\n");

    let blocks_path = derived.join("blocks.structured.jsonl");
    fs::write(&blocks_path, blocks_jsonl).unwrap();

    // Exact wire shape emitted by paperforge-ocr-export::bundle::figure_inventory_json
    let fig_inv_path = derived.join("figure_inventory.json");
    fs::write(
        &fig_inv_path,
        serde_json::to_string(&json!({
            "matched_figures": [
                {
                    "figure_id": "fig_001",
                    "figure_number": 1,
                    "page": 2,
                    "legend_block_id": "b10",
                    "asset_block_ids": ["b9"],
                    "inner_text_block_ids": ["b11", "b12"],
                    "text": "Figure 1. Architecture of Evoformer blocks.",
                    "crop_bbox": { "x0": 0.08, "y0": 0.10, "x1": 0.92, "y1": 0.50, "space": "page_normalized" },
                    "image_path": "exports/assets/fig_001.png",
                    "association_status": "matched",
                    "confidence": 0.97
                },
                {
                    // Opaque ID with HOLD status — must resolve via synthesized "Figure 2" label
                    "figure_id": "cluster_alpha",
                    "figure_number": 2,
                    "page": 4,
                    "legend_block_id": "b20",
                    "asset_block_ids": ["b19"],
                    "inner_text_block_ids": ["b21"],
                    "text": "Figure 2. Predicted aligned error matrix.",
                    "crop_bbox": { "x0": 0.10, "y0": 0.20, "x1": 0.85, "y1": 0.65, "space": "page_normalized" },
                    "image_path": null,
                    "association_status": "HOLD",
                    "confidence": 0.72
                }
            ],
            "ledger_snapshot": { "conflict_count": 0 }
        }))
        .unwrap(),
    )
    .unwrap();

    // Exact wire shape emitted by paperforge-ocr-export::bundle::table_inventory_json
    let tbl_inv_path = derived.join("table_inventory.json");
    fs::write(
        &tbl_inv_path,
        serde_json::to_string(&json!({
            "tables": [
                {
                    "table_id": "tbl_001",
                    "table_number": 1,
                    "page": 3,
                    "caption_block_id": "b30",
                    "asset_block_ids": ["b31"],
                    "caption_text": "Table 1. CASP14 accuracy summary.",
                    "crop_bbox": { "x0": 0.06, "y0": 0.15, "x1": 0.94, "y1": 0.42, "space": "page_normalized" },
                    "assistive_text": "<table><tr><td>GDT</td><td>92.4</td></tr></table>",
                    "has_asset": true,
                    "status": "matched",
                    "confidence": 0.96
                },
                {
                    // Opaque ID resolved via synthesized "Table 2" label and render_bbox fallback
                    "table_id": "t_opaque",
                    "table_number": 2,
                    "page": 5,
                    "caption_block_id": "b40",
                    "asset_block_ids": ["b41"],
                    "caption_text": "Table 2. Ablation study.",
                    "render_bbox": [60.0, 200.0, 940.0, 500.0],
                    "page_width": 1000.0,
                    "page_height": 1000.0,
                    "has_asset": true,
                    "status": "matched"
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let blocks = load_blocks_jsonl(&blocks_path).unwrap();
    assert_eq!(
        blocks.len(),
        5,
        "5 valid blocks loaded, 1 malformed skipped"
    );
    assert_eq!(blocks[1].bbox, Some([0.08, 0.14, 0.48, 0.24]));
    assert_eq!(blocks[4].bbox, Some([100.0, 200.0, 500.0, 260.0]));

    let mut objs = load_inventory_json(&fig_inv_path, ObjectKind::Figure).unwrap();
    assert_eq!(objs.len(), 2);
    assert_eq!(objs[0].label, "Figure 1");
    assert_eq!(objs[0].status, "matched");
    assert_eq!(objs[0].associated_text_block_ids, vec!["b11", "b12"]);
    assert_eq!(objs[1].label, "Figure 2");
    assert_eq!(objs[1].status, "hold");

    let tbls = load_inventory_json(&tbl_inv_path, ObjectKind::Table).unwrap();
    assert_eq!(tbls.len(), 2);
    assert_eq!(tbls[0].label, "Table 1");
    assert_eq!(tbls[0].bbox, [0.06, 0.15, 0.94, 0.42]);
    assert_eq!(tbls[1].label, "Table 2");
    assert_eq!(tbls[1].status, "matched");
    objs.extend(tbls);

    let idx = GroundingIndex::build(blocks, objs);
    assert_eq!(idx.block_count(), 5);
    assert_eq!(idx.object_count(), 4);

    // Quote grounding on paperforge-ocr-rs SpaceBBox block
    let q_rs = idx
        .ground(&GroundRequest::quote(
            "predicts protein structures with atomic accuracy",
        ))
        .unwrap();
    assert_eq!(q_rs.status, GroundStatus::Exact);
    assert_eq!(q_rs.stage, GroundStage::ExactSentence);
    assert_eq!(q_rs.page, 1);
    assert_eq!(q_rs.anchor_id, "b2");
    assert!(q_rs.rects[0].iter().all(|&v| (0.0..=1.0).contains(&v)));

    // Quote grounding on legacy array bbox block
    let q_legacy = idx
        .ground(&GroundRequest::quote(
            "Legacy Python array bounding box compatibility",
        ))
        .unwrap();
    assert_eq!(q_legacy.status, GroundStatus::Exact);
    assert_eq!(q_legacy.page, 3);
    assert_eq!(q_legacy.anchor_id, "legacy_5");

    // Object grounding: Figure 1, opaque Figure 2, Table 1, opaque Table 2
    let f1 = idx.ground_object("Fig. 1", None).unwrap();
    assert_eq!(f1.stage, GroundStage::ExactObject);
    assert_eq!(f1.page, 2);
    assert_eq!(f1.figure_id, "fig_001");
    assert_eq!(f1.rects, vec![[0.08, 0.1, 0.92, 0.5]]);

    let f2 = idx.ground_object("Figure 2", None).unwrap();
    assert_eq!(f2.stage, GroundStage::ExactObject);
    assert_eq!(f2.page, 4);
    assert_eq!(f2.figure_id, "cluster_alpha");
    assert_eq!(f2.rects, vec![[0.1, 0.2, 0.85, 0.65]]);

    let t1 = idx.ground_object("Table 1", None).unwrap();
    assert_eq!(t1.stage, GroundStage::ExactObject);
    assert_eq!(t1.page, 3);
    assert_eq!(t1.rects, vec![[0.06, 0.15, 0.94, 0.42]]);

    let t2 = idx.ground_object("tbl-2", None).unwrap();
    assert_eq!(t2.stage, GroundStage::ExactObject);
    assert_eq!(t2.page, 5);
    assert_eq!(t2.rects, vec![[0.06, 0.2, 0.94, 0.5]]);

    // Running page_header/page_footer/watermark skipped in caption fallback
    let missing_fig = idx.ground_object("Figure 99", None);
    assert!(missing_fig.is_err());

    // LineBox and CharBox also accept SpaceBBox JSON objects
    let line_blk: GroundBlock = serde_json::from_value(json!({
        "block_id": "lb1",
        "page": 1,
        "role": "body_paragraph",
        "text": "abc",
        "bbox": { "x0": 0.1, "y0": 0.2, "x1": 0.5, "y1": 0.3, "space": "page_normalized" },
        "lines": [{
            "text": "abc",
            "bbox": { "x0": 0.1, "y0": 0.2, "x1": 0.5, "y1": 0.25, "space": "page_normalized" },
            "chars": [{
                "text": "a",
                "bbox": { "x0": 0.1, "y0": 0.2, "x1": 0.2, "y1": 0.25, "space": "page_normalized" }
            }]
        }]
    }))
    .unwrap();
    assert_eq!(line_blk.lines[0].bbox, [0.1, 0.2, 0.5, 0.25]);
    assert_eq!(
        line_blk.lines[0].chars[0],
        CharBox {
            text: "a".into(),
            bbox: [0.1, 0.2, 0.2, 0.25],
        }
    );

    // Hit grounding skips page_header/page_footer/watermark
    let hdr_only_hit = GroundingHit {
        paper_id: "af2_full".into(),
        unit_id: "u_hdr".into(),
        source: "body".into(),
        text: "Journal Header — Preprint 2026".into(),
        page_span: vec![1, 1],
        ..GroundingHit::default()
    };
    let hit_res = idx.resolve_hit_grounding(&hdr_only_hit, "Journal Header");
    assert!(
        hit_res.as_ref().map_or(true, |r| r.anchor_id != "p1:b1"),
        "page_header must be treated as noise during hit grounding, got {hit_res:?}"
    );

    // Real pdf_user SpaceBBox with page_width/page_height normalizes cleanly
    let pdf_user_blk: GroundBlock = serde_json::from_value(json!({
        "block_id": "pu1",
        "page": 1,
        "role": "body_paragraph",
        "text": "Normalized from PDF user points.",
        "bbox": { "x0": 61.2, "y0": 79.2, "x1": 306.0, "y1": 158.4, "space": "pdf_user" },
        "page_width": 612.0,
        "page_height": 792.0
    }))
    .unwrap();
    let pu_idx = GroundingIndex::build(vec![pdf_user_blk], vec![]);
    let pu_res = pu_idx
        .ground(&GroundRequest::quote("Normalized from PDF user points"))
        .unwrap();
    assert_eq!(pu_res.status, GroundStatus::Exact);
    assert_eq!(pu_res.block_bbox, Some([0.1, 0.1, 0.5, 0.2]));

    let _ = fs::remove_dir_all(&dir);
}
