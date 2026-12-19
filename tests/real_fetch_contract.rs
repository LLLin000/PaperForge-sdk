//! Optional real-binary contract test for PaperForge-fetch.
//!
//! Run with:
//!   PAPERFORGE_FETCH_BIN=path/to/paperforge-fetch.exe cargo test --test real_fetch_contract
//!
//! The test skips when the environment variable is absent so the SDK CI remains
//! independent of a locally built fetch binary.

use paperforge_sdk::{ClientConfig, PaperForgeClient, RunOptions, ToolRequest, STATUS_SUCCEEDED};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "paperforge-sdk-real-fetch-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fetch_binary() -> Option<PathBuf> {
    let raw = std::env::var_os("PAPERFORGE_FETCH_BIN")?;
    let path = PathBuf::from(raw);
    if path.is_file() {
        Some(path)
    } else {
        eprintln!(
            "PAPERFORGE_FETCH_BIN does not point to a file: {}",
            path.display()
        );
        None
    }
}

const SAMPLE_JATS_XML: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<article>
  <front>
    <journal-meta><journal-title-group><journal-title>Contract Journal</journal-title></journal-title-group></journal-meta>
    <article-meta>
      <article-id pub-id-type="doi">10.1000/contract-test</article-id>
      <title-group><article-title>SDK Real Binary Contract Test</article-title></title-group>
      <pub-date><year>2026</year></pub-date>
    </article-meta>
  </front>
  <body>
    <sec><title>Introduction</title><p>This is a substantive full-text body used to verify the real PaperForge-fetch binary through the SDK protocol.</p></sec>
    <sec><title>Results</title><p>The renderer must produce a PDF artifact and the SDK must expose it as generated_pdf.</p></sec>
  </body>
</article>"#;

#[test]
fn real_fetch_binary_matches_sdk_contract() {
    let Some(binary) = fetch_binary() else {
        eprintln!("skipping real fetch contract test: PAPERFORGE_FETCH_BIN is not set");
        return;
    };
    let temp = TempDir::new("contract");
    let data_dir = temp.0.join("fresh").join("data");
    let output_dir = temp.0.join("out");
    std::env::set_var("PAPERFORGE_FETCH_DATA_DIR", &data_dir);
    std::env::set_var("PAPERFORGE_FETCH_OUTPUT_DIR", &output_dir);

    let client = PaperForgeClient::with_config(ClientConfig::new().with_fetch_binary(&binary));
    let capability = client.capability("fetch").expect("fetch capability");
    assert!(
        capability.available,
        "fetch binary unavailable: {capability:?}"
    );
    assert_ne!(capability.tool_version, "unknown");
    assert!(capability.operations.contains(&"fetch.fetch".to_string()));
    assert!(capability.operations.contains(&"fetch.doctor".to_string()));
    assert!(capability
        .operations
        .contains(&"fetch.render_pdf".to_string()));

    let doctor = client.run(&ToolRequest::new("fetch.doctor"), RunOptions::default());
    assert_eq!(
        doctor.status, STATUS_SUCCEEDED,
        "doctor failed: {:?}",
        doctor.error
    );
    assert_eq!(doctor.metadata["ok"], true);
    assert_eq!(doctor.metadata["data_dir_ok"], true);
    assert_eq!(doctor.metadata["ledger_ok"], true);
    assert!(data_dir.join("ledger.sqlite").is_file());

    let xml_path = temp.0.join("contract.xml");
    fs::write(&xml_path, SAMPLE_JATS_XML).unwrap();
    let out_pdf = temp.0.join("contract.pdf");
    let render = client.run(
        &ToolRequest::new("fetch.render_pdf")
            .input_path(&xml_path)
            .option("out", out_pdf.to_string_lossy().into_owned()),
        RunOptions::default(),
    );
    assert_eq!(
        render.status, STATUS_SUCCEEDED,
        "render_pdf failed: {:?}",
        render.error
    );
    let artifact = render
        .artifact("generated_pdf")
        .expect("render_pdf must expose generated_pdf artifact");
    assert!(artifact.path.is_file(), "artifact path missing");
    assert_eq!(artifact.media_type, "application/pdf");
    assert!(artifact.bytes.unwrap_or(0) > 0);
    assert_eq!(&fs::read(&artifact.path).unwrap()[..5], b"%PDF-");
}
