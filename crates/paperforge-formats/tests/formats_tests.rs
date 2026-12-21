use paperforge_formats::{
    detect_format, normalize_bytes, normalize_html, normalize_jats_xml, normalize_markdown,
    DocumentFormat, FormatError,
};

const SAMPLE_PMC_JATS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE article PUBLIC "-//NLM//DTD JATS (Z39.96) Journal Archiving and Interchange DTD v1.3 20210610//EN" "JATS-archivearticle1-3.dtd">
<article xmlns:xlink="http://www.w3.org/1999/xlink" article-type="research-article" dtd-version="1.3">
  <front>
    <journal-meta>
      <journal-title-group>
        <journal-title>Radiology Artificial Intelligence</journal-title>
      </journal-title-group>
    </journal-meta>
    <article-meta>
      <article-id pub-id-type="pmid">39001234</article-id>
      <article-id pub-id-type="pmc">PMC11223344</article-id>
      <article-id pub-id-type="doi">10.1148/RYAI.240099</article-id>
      <title-group>
        <article-title>Automated Vertebral Fracture Triage Using Deep Learning &amp; CT</article-title>
      </title-group>
      <abstract>
        <sec>
          <title>Purpose</title>
          <p>To evaluate a deep learning pipeline for opportunistic vertebral fracture detection.</p>
        </sec>
        <sec>
          <title>Results</title>
          <p>Area under the ROC curve reached 0.96 (95% CI: 0.94&ndash;0.98).</p>
        </sec>
      </abstract>
    </article-meta>
  </front>
  <body>
    <sec id="sec1" sec-type="intro">
      <title>Introduction</title>
      <p>Vertebral compression fractures remain underreported on routine chest and abdominal CT.</p>
    </sec>
    <sec id="sec2" sec-type="methods">
      <title>Materials and Methods</title>
      <p>This retrospective multicenter cohort included 1,240 patients imaged between 2019 and 2023.</p>
      <sec id="sec2_1">
        <title>Image Preprocessing</title>
        <p><![CDATA[All CT volumes were resampled to 1.0 mm isotropic spacing & normalized.]]></p>
      </sec>
      <table-wrap id="tab1">
        <label>Table 1</label>
        <caption><p>Diagnostic performance across external validation sites.</p></caption>
        <table>
          <thead>
            <tr><th>Cohort</th><th>AUROC</th><th>Sensitivity</th></tr>
          </thead>
          <tbody>
            <tr><td>Site A</td><td>0.96</td><td>92%</td></tr>
            <tr><td>Site B</td><td>0.94</td><td>89%</td></tr>
          </tbody>
        </table>
      </table-wrap>
      <fig id="fig1">
        <label>Figure 1</label>
        <caption><p>ROC curves for internal and external test sets.</p></caption>
        <graphic xlink:href="fig1.tif"/>
      </fig>
    </sec>
  </body>
  <back>
    <ref-list>
      <ref id="r1">
        <label>1</label>
        <mixed-citation>Smith A, Lee B. Vertebral triage with CNNs. Radiology. 2023;306:101-110. <pub-id pub-id-type="doi">10.1148/radiol.220001</pub-id></mixed-citation>
      </ref>
      <ref id="r2">
        <label>2</label>
        <mixed-citation>Chen Y. Opportunistic osteoporosis screening. Lancet Digit Health. 2024;6:e12-e20.</mixed-citation>
      </ref>
    </ref-list>
  </back>
</article>"#;

const SAMPLE_NATURE_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>Fallback Title | Nature Medicine</title>
  <meta name="citation_title" content="Multimodal Foundation Models for Clinical Radiology">
  <meta name="citation_doi" content="https://doi.org/10.1038/s41591-025-00042-1">
  <script type="application/ld+json">
    {"@type":"ScholarlyArticle","headline":"Multimodal Foundation Models for Clinical Radiology","description":"We benchmark multimodal foundation models across twelve diagnostic radiology tasks and demonstrate strong calibration."}
  </script>
  <style>.c-article-body { color: #111; }</style>
</head>
<body>
  <header>
    <nav>Navigation Menu | Subscribe | Log in</nav>
  </header>
  <div class="cookie-banner">Accept all cookies to continue reading.</div>
  <main>
    <article>
      <h1 class="c-article-title">Multimodal Foundation Models for Clinical Radiology</h1>
      <div class="c-article-metrics-bar">12,345 Accesses | 42 Citations</div>
      <div id="Abs1-content" class="c-article-section__content abstract">
        <p>We benchmark multimodal foundation models across twelve diagnostic radiology tasks and demonstrate strong calibration.</p>
      </div>
      <div class="c-article-body">
        <h2>Introduction</h2>
        <p>Clinical imaging requires accurate localization and uncertainty calibration <script type="math/tex">p(y \mid x)</script> before deployment.</p>
        <h3>Study Design</h3>
        <p>We evaluated five pretrained models on three independent hospital cohorts.</p>
        <p>Purchase this article for $39.95 to access supplementary videos.</p>
        <figure>
          <img src="fig1.png" alt="Workflow">
          <figcaption>Fig. 1: End-to-end multimodal evaluation workflow.</figcaption>
        </figure>
        <table>
          <caption>Model comparison on chest radiography.</caption>
          <tr><th>Model</th><th>AUROC</th></tr>
          <tr><td>Model X</td><td>0.91</td></tr>
        </table>
        <section id="references" class="c-article-references">
          <ol>
            <li>Smith, J. et al. Calibration of medical imaging models. Nature 610, 100-108 (2022).</li>
          </ol>
        </section>
      </div>
    </article>
  </main>
  <aside class="sidebar">Related Articles</aside>
  <footer>Copyright 2025 Springer Nature Limited</footer>
  <script>window.__tracking = true; alert('noise');</script>
</body>
</html>"#;

const SAMPLE_MARKDOWN: &str = r#"---
title: "Clinical Evidence Grounding for Long PDFs"
doi: "10.1000/pf.2026.007"
---

# Clinical Evidence Grounding for Long PDFs

> [!abstract]
> Exact bounding-box grounding reduces citation hallucination in multi-paper synthesis.

## Introduction

Long clinical guidelines contain dense tables and footnotes that challenge naive chunkers.

### Motivation

Clinicians require verifiable page and region anchors for every quantitative claim.

## Methods

We align extracted markdown blocks against layout coordinates with deterministic folding.

## References

1. Lin L. PaperForge Architecture. arXiv 2026.
[2] Doe J. Citation Verification. Nature 2025.
"#;

#[test]
fn detects_all_supported_formats() {
    assert_eq!(
        detect_format(b"%PDF-1.7\n%\xe2\xe3\xcf\xd3", None, None),
        DocumentFormat::Pdf
    );
    assert_eq!(
        detect_format(b"  \n%PDF-1.5\n", Some("paper.bin"), None),
        DocumentFormat::Pdf
    );
    assert_eq!(
        detect_format(SAMPLE_PMC_JATS.as_bytes(), None, None),
        DocumentFormat::JatsXml
    );
    assert_eq!(
        detect_format(SAMPLE_NATURE_HTML.as_bytes(), None, None),
        DocumentFormat::PublisherHtml
    );
    assert_eq!(
        detect_format(SAMPLE_MARKDOWN.as_bytes(), None, None),
        DocumentFormat::Markdown
    );
    assert_eq!(
        detect_format(b"Just a simple paragraph of plain text.", None, None),
        DocumentFormat::PlainText
    );
    assert_eq!(
        detect_format(
            b"some content",
            Some("paper.nxml"),
            Some("application/octet-stream")
        ),
        DocumentFormat::JatsXml
    );
    assert_eq!(
        detect_format(b"plain notes", None, Some("text/markdown; charset=utf-8")),
        DocumentFormat::Markdown
    );
    assert_eq!(
        detect_format(&[0x89, 0x50, 0x4E, 0x47, 0x00, 0x01, 0x02], None, None),
        DocumentFormat::Unknown
    );
}

#[test]
fn normalizes_pmc_jats_xml_full_structure() {
    let doc = normalize_jats_xml(SAMPLE_PMC_JATS);
    assert_eq!(doc.format, DocumentFormat::JatsXml);
    assert_eq!(
        doc.title.as_deref(),
        Some("Automated Vertebral Fracture Triage Using Deep Learning & CT")
    );
    assert_eq!(doc.doi.as_deref(), Some("10.1148/ryai.240099"));
    let abs = doc.abstract_text.as_deref().expect("abstract present");
    assert!(abs.contains("Purpose: To evaluate a deep learning pipeline"));
    assert!(abs.contains("0.94\u{2013}0.98"));

    assert_eq!(doc.sections.len(), 2);
    assert_eq!(doc.sections[0].heading, "Introduction");
    assert_eq!(doc.sections[1].heading, "Materials and Methods");
    assert_eq!(doc.sections[1].subsections.len(), 1);
    assert_eq!(
        doc.sections[1].subsections[0].heading,
        "Image Preprocessing"
    );
    assert!(doc.sections[1].subsections[0].paragraphs[0].contains("1.0 mm isotropic spacing"));

    assert_eq!(doc.references.len(), 2);
    assert!(doc.references[0].contains("Vertebral triage with CNNs"));
    assert!(doc.references[0].contains("10.1148/radiol.220001"));

    assert!(doc.fulltext_markdown.contains("## Abstract"));
    assert!(doc.fulltext_markdown.contains("### Image Preprocessing"));
    assert!(doc
        .fulltext_markdown
        .contains("| Cohort | AUROC | Sensitivity |"));
    assert!(doc.fulltext_markdown.contains("**Figure 1:** ROC curves"));
    assert!(doc.fulltext_markdown.contains("## References"));

    assert!(doc.blocks.iter().any(|b| b.role == "title"));
    assert!(doc.blocks.iter().any(|b| b.role == "abstract"));
    assert!(doc.blocks.iter().any(|b| b.role == "paragraph"
        && b.section_path == "Materials and Methods > Image Preprocessing"));
    assert!(doc.blocks.iter().any(|b| b.role == "table_caption"));
    assert!(doc.blocks.iter().any(|b| b.role == "figure_caption"));
    assert!(doc.blocks.iter().any(|b| b.role == "reference"));
    // Strictly monotonic ordering
    for (idx, b) in doc.blocks.iter().enumerate() {
        assert_eq!(b.order, idx + 1);
    }
}

#[test]
fn normalizes_publisher_html_and_strips_chrome() {
    let doc = normalize_html(SAMPLE_NATURE_HTML);
    assert_eq!(doc.format, DocumentFormat::PublisherHtml);
    assert_eq!(
        doc.title.as_deref(),
        Some("Multimodal Foundation Models for Clinical Radiology")
    );
    assert_eq!(doc.doi.as_deref(), Some("10.1038/s41591-025-00042-1"));
    assert!(doc
        .abstract_text
        .as_deref()
        .is_some_and(|a| a.contains("twelve diagnostic radiology tasks")));

    // Noise elements stripped
    let md = &doc.fulltext_markdown;
    assert!(!md.contains("Navigation Menu"));
    assert!(!md.contains("Accept all cookies"));
    assert!(!md.contains("Related Articles"));
    assert!(!md.contains("window.__tracking"));
    assert!(!md.contains("12,345 Accesses"));
    assert!(!md.contains("Purchase this article"));
    assert!(!md.contains("Springer Nature Limited"));

    // Content & MathJax preserved
    assert!(md.contains("$p(y \\mid x)$"));
    assert!(md.contains("## Introduction"));
    assert!(md.contains("### Study Design"));
    assert!(md.contains("Fig. 1: End-to-end multimodal evaluation workflow."));
    assert!(md.contains("| Model | AUROC |"));
    assert_eq!(doc.references.len(), 1);
    assert!(doc.references[0].contains("Calibration of medical imaging models"));
}

#[test]
fn normalizes_lancet_style_html_with_sibling_abstract_no_jsonld() {
    let html = r#"<!DOCTYPE html>
<html>
<head>
  <meta name="dc.title" content="Early Antibiotic Stewardship in Sepsis">
  <meta name="prism.doi" content="doi:10.1016/S0140-6736(25)00123-4">
</head>
<body>
  <div id="abstracts" class="abstract">
    <h2>Summary</h2>
    <p>Background: Timely antibiotic de-escalation improves antimicrobial stewardship.</p>
    <p>Findings: Mortality remained non-inferior across 18 participating hospitals.</p>
  </div>
  <div id="body" class="Body">
    <h2>Introduction</h2>
    <p>Sepsis management balances rapid empiric therapy against antimicrobial resistance.</p>
    <h2>Interpretation</h2>
    <p>Protocolized review at 48 hours safely reduced broad-spectrum exposure.</p>
  </div>
</body>
</html>"#;
    let doc = normalize_html(html);
    assert_eq!(
        doc.title.as_deref(),
        Some("Early Antibiotic Stewardship in Sepsis")
    );
    assert_eq!(doc.doi.as_deref(), Some("10.1016/s0140-6736(25)00123-4"));
    let abs = doc
        .abstract_text
        .as_deref()
        .expect("sibling abstract extracted");
    assert!(abs.contains("Background: Timely antibiotic de-escalation"));
    assert!(abs.contains("Findings: Mortality remained non-inferior"));
    assert_eq!(doc.sections.len(), 2);
    assert_eq!(doc.sections[0].heading, "Introduction");
    assert_eq!(doc.sections[1].heading, "Interpretation");
}

#[test]
fn normalizes_markdown_and_converts_to_document_ir() {
    let doc = normalize_markdown(SAMPLE_MARKDOWN);
    assert_eq!(doc.format, DocumentFormat::Markdown);
    assert_eq!(
        doc.title.as_deref(),
        Some("Clinical Evidence Grounding for Long PDFs")
    );
    assert_eq!(doc.doi.as_deref(), Some("10.1000/pf.2026.007"));
    assert!(doc
        .abstract_text
        .as_deref()
        .is_some_and(|a| a.contains("Exact bounding-box grounding")));
    assert_eq!(doc.sections.len(), 2);
    assert_eq!(doc.sections[0].subsections.len(), 1);
    assert_eq!(doc.references.len(), 2);

    // Roundtrip serde JSON
    let json = serde_json::to_string(&doc).unwrap();
    let decoded: paperforge_formats::NormalizedDocument = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, doc);

    // Protocol DocumentIR bridge
    let ir = doc.to_document_ir("doc-42");
    assert_eq!(ir.doc_id, "doc-42");
    assert_eq!(ir.title, doc.title);
    assert_eq!(ir.blocks.len(), doc.blocks.len());
    assert_eq!(ir.metadata["source_format"], "markdown");
    assert_eq!(ir.metadata["doi"], "10.1000/pf.2026.007");
}

#[test]
fn normalize_bytes_routes_and_handles_errors() {
    assert_eq!(
        normalize_bytes(b"", None, None).unwrap_err(),
        FormatError::EmptyInput
    );
    assert_eq!(
        normalize_bytes(b"%PDF-1.7\nbody", Some("a.pdf"), Some("application/pdf")).unwrap_err(),
        FormatError::PdfRequiresOcr
    );
    assert_eq!(
        normalize_bytes(&[0xFF, 0xFE, 0x00, 0x01], None, None).unwrap_err(),
        FormatError::UnsupportedFormat(DocumentFormat::Unknown)
    );
    assert!(matches!(
        normalize_bytes(&[0xFF, 0xFE, 0xFD], Some("bad.md"), Some("text/markdown")).unwrap_err(),
        FormatError::InvalidUtf8(_)
    ));

    let jats = normalize_bytes(SAMPLE_PMC_JATS.as_bytes(), Some("pmc.nxml"), None).unwrap();
    assert_eq!(jats.format, DocumentFormat::JatsXml);
    let html = normalize_bytes(SAMPLE_NATURE_HTML.as_bytes(), Some("article.html"), None).unwrap();
    assert_eq!(html.format, DocumentFormat::PublisherHtml);
    let plain = normalize_bytes(
        b"Title Line\n\nBody paragraph text.",
        Some("notes.txt"),
        None,
    )
    .unwrap();
    assert_eq!(plain.format, DocumentFormat::PlainText);
    assert_eq!(plain.title.as_deref(), Some("Title Line"));
}

#[test]
fn handles_malformed_xml_and_html_without_panicking() {
    for bad_xml in [
        "",
        "<<<not xml at all",
        "<article><front><article-meta><article-title>Unclosed title",
        "<!-- unterminated comment",
        "<![CDATA[unterminated cdata",
        "<article><sec><title>Only Sec</title><p>Body &unknown; &#999999999; text",
    ] {
        let doc = normalize_jats_xml(bad_xml);
        assert_eq!(doc.format, DocumentFormat::JatsXml);
    }

    for bad_html in [
        "",
        "<html><head><title>Broken",
        "<script>unterminated script",
        "<div><p>Paragraph 1<p>Paragraph 2<img src='x'><br><span>tail",
        "<<<><///div><a href=\"unterminated",
    ] {
        let doc = normalize_html(bad_html);
        assert_eq!(doc.format, DocumentFormat::PublisherHtml);
    }
}
