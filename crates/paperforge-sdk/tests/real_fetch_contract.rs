//! Optional real-binary contract test for PaperForge-fetch.
//!
//! Run with:
//!   PAPERFORGE_FETCH_BIN=path/to/paperforge-fetch.exe cargo test --test real_fetch_contract
//!
//! The test skips when the environment variable is absent so the SDK CI remains
//! independent of a locally built fetch binary.

use paperforge_sdk::{
    ClientConfig, Event, PaperForgeClient, RunOptions, ToolRequest, STATUS_CANCELLED,
    STATUS_SUCCEEDED,
};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
    for op in [
        "fetch.search",
        "fetch.fetch",
        "fetch.batch",
        "fetch.render_pdf",
        "fetch.export_paperforge",
        "fetch.doctor",
        "fetch.jobs",
        "fetch.sessions",
        "fetch.unlock",
        "fetch.schools",
        "fetch.export_citations",
    ] {
        assert!(
            capability.operations.contains(&op.to_string()),
            "missing capability operation {op}"
        );
    }

    // Verify CLI advertises --no-config and --cancel-stdin
    let root_help = Command::new(&binary)
        .arg("--help")
        .output()
        .expect("run paperforge-fetch --help");
    let root_help_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&root_help.stdout),
        String::from_utf8_lossy(&root_help.stderr)
    );
    assert!(
        root_help_text.contains("--no-config"),
        "expected --no-config in root --help:\n{root_help_text}"
    );

    let fetch_help = Command::new(&binary)
        .args(["fetch", "--help"])
        .output()
        .expect("run paperforge-fetch fetch --help");
    let fetch_help_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&fetch_help.stdout),
        String::from_utf8_lossy(&fetch_help.stderr)
    );
    assert!(
        fetch_help_text.contains("--cancel-stdin"),
        "expected --cancel-stdin in fetch --help:\n{fetch_help_text}"
    );

    // 1. fetch.doctor (including browser_detected and widget_available keys)
    let doctor = client.run(
        &ToolRequest::new("fetch.doctor").option("no_config", true),
        RunOptions::default(),
    );
    assert_eq!(
        doctor.status, STATUS_SUCCEEDED,
        "doctor failed: {:?}",
        doctor.error
    );
    assert_eq!(doctor.metadata["ok"], true);
    assert_eq!(doctor.metadata["data_dir_ok"], true);
    assert_eq!(doctor.metadata["ledger_ok"], true);
    assert!(
        doctor.metadata["browser_detected"].is_boolean(),
        "doctor missing boolean browser_detected: {:?}",
        doctor.metadata
    );
    assert!(
        doctor.metadata["widget_available"].is_boolean(),
        "doctor missing boolean widget_available: {:?}",
        doctor.metadata
    );
    assert!(data_dir.join("ledger.sqlite").is_file());

    // 2. fetch.render_pdf
    let xml_path = temp.0.join("contract.xml");
    fs::write(&xml_path, SAMPLE_JATS_XML).unwrap();
    let out_pdf = temp.0.join("contract.pdf");
    let render = client.run(
        &ToolRequest::new("fetch.render_pdf")
            .input_path(&xml_path)
            .option("out", out_pdf.to_string_lossy().into_owned())
            .option("no_config", true),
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

    // 3. fetch.schools
    let schools_all = client.run(
        &ToolRequest::new("fetch.schools").option("no_config", true),
        RunOptions::default(),
    );
    assert_eq!(
        schools_all.status, STATUS_SUCCEEDED,
        "schools failed: {:?}",
        schools_all.error
    );
    let school_list = schools_all.metadata["schools"]
        .as_array()
        .expect("schools metadata must contain schools array");
    assert!(
        !school_list.is_empty(),
        "expected non-empty school preset list"
    );

    let schools_ezproxy = client.run(
        &ToolRequest::new("fetch.schools")
            .option("query", "ezproxy")
            .option("no_config", true),
        RunOptions::default(),
    );
    assert_eq!(
        schools_ezproxy.status, STATUS_SUCCEEDED,
        "schools ezproxy query failed: {:?}",
        schools_ezproxy.error
    );
    assert!(
        !schools_ezproxy.metadata["schools"]
            .as_array()
            .unwrap()
            .is_empty(),
        "expected at least one ezproxy preset"
    );

    // 4. fetch.sessions
    let sessions = client.run(
        &ToolRequest::new("fetch.sessions")
            .option("local", true)
            .option("no_config", true),
        RunOptions::default(),
    );
    assert_eq!(
        sessions.status, STATUS_SUCCEEDED,
        "sessions failed: {:?}",
        sessions.error
    );
    assert!(
        !sessions.metadata.is_empty(),
        "sessions metadata should be a non-empty report object"
    );

    // 5. fetch.jobs
    let jobs = client.run(
        &ToolRequest::new("fetch.jobs")
            .option("action", "list")
            .option("no_config", true),
        RunOptions::default(),
    );
    assert_eq!(
        jobs.status, STATUS_SUCCEEDED,
        "jobs list failed: {:?}",
        jobs.error
    );
    assert_eq!(jobs.metadata["action"], "list");
    assert!(
        jobs.metadata["jobs"].is_array(),
        "jobs metadata must contain jobs array: {:?}",
        jobs.metadata
    );

    // 6. fetch.fetch dry_run
    let dry_run = client.run(
        &ToolRequest::fetch_fetch(&["10.1000/contract-dry-run".to_string()], &output_dir)
            .option("dry_run", true)
            .option("no_config", true),
        RunOptions::default().timeout(Duration::from_secs(30)),
    );
    assert_eq!(
        dry_run.status, STATUS_SUCCEEDED,
        "fetch dry_run failed: {:?}",
        dry_run.error
    );
    assert_eq!(dry_run.metadata["dry_run"], true);
    assert_eq!(dry_run.metadata["total"], 1);

    // 7. fetch.fetch graceful cancellation via --cancel-stdin
    let cancel_dois: Vec<String> = (0..12)
        .map(|i| format!("10.1000/sdk-contract-cancel-{i}"))
        .collect();
    let cancel = Arc::new(AtomicBool::new(false));
    let timer_flag = cancel.clone();
    let handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        timer_flag.store(true, Ordering::Relaxed);
    });
    let cb_flag = cancel.clone();
    let mut on_event = |event: &Event| {
        if event.stage == "fetch" && event.state == "progress" {
            cb_flag.store(true, Ordering::Relaxed);
        }
    };
    let cancelled = client.run(
        &ToolRequest::fetch_fetch(&cancel_dois, &output_dir).option("no_config", true),
        RunOptions::default()
            .on_event(&mut on_event)
            .cancel(cancel)
            .timeout(Duration::from_secs(15)),
    );
    handle.join().unwrap();
    assert_eq!(
        cancelled.status, STATUS_CANCELLED,
        "expected cancelled status from --cancel-stdin, got: {cancelled:?}"
    );
    assert_eq!(
        cancelled.error.as_ref().map(|e| e.code.as_str()),
        Some("cancelled")
    );
}
