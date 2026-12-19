use paperforge_sdk::{
    read_events, ClientConfig, Event, PaperForgeClient, RunOptions, ToolCommand, ToolRequest,
    STATUS_CANCELLED, STATUS_FAILED, STATUS_PARTIAL, STATUS_SUCCEEDED,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let count = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "paperforge-sdk-test-{name}-{}-{count}-{nanos}",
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

fn python() -> Option<String> {
    for candidate in ["python", "python3", "py"] {
        let status = Command::new(candidate).arg("--version").output();
        if let Ok(output) = status {
            if output.status.success() {
                return Some(candidate.to_string());
            }
        }
    }
    None
}

fn fake_command(tool: &str) -> Option<ToolCommand> {
    let python = python()?;
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("fake_pfsdk_tool.py");
    Some(
        ToolCommand::new(python)
            .with_arg(script.to_string_lossy().into_owned())
            .with_arg(tool),
    )
}

fn fake_client() -> Option<PaperForgeClient> {
    Some(PaperForgeClient::with_config(
        ClientConfig::new()
            .with_ocr_command(fake_command("ocr")?)
            .with_trans_command(fake_command("trans")?)
            .with_fetch_command(fake_command("fetch")?),
    ))
}

fn write_dummy(path: &Path, content: &[u8]) {
    fs::write(path, content).unwrap();
}

#[test]
fn capabilities_report_independent_tool_versions() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping adapter capability test");
        return;
    };
    let capabilities = client.capabilities();
    for tool in ["ocr", "trans", "fetch"] {
        let capability = capabilities.get(tool).unwrap();
        assert!(capability.available, "{tool} should be available");
        assert_eq!(capability.tool, tool);
        assert_eq!(capability.tool_version, "0.1.0-fake");
        assert_eq!(capability.protocol_version, "0.1.0");
    }
    assert!(capabilities["ocr"]
        .operations
        .contains(&"ocr.parse".to_string()));
    assert!(capabilities["trans"]
        .operations
        .contains(&"trans.translate".to_string()));
    assert!(capabilities["fetch"]
        .operations
        .contains(&"fetch.fetch".to_string()));
}

#[test]
fn ocr_parse_streams_events_writes_event_file_and_artifacts() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping OCR adapter test");
        return;
    };
    let temp = TempDir::new("ocr");
    let source = temp.0.join("payload.json");
    write_dummy(&source, b"{}");
    let bundle_dir = temp.0.join("bundle");
    let event_file = temp.0.join("events.jsonl");
    let mut events: Vec<Event> = Vec::new();
    let mut callback = |event: &Event| events.push(event.clone());
    let request = ToolRequest::ocr_parse(&source, &bundle_dir).option("provider", "preparsed");
    let result = client.run(
        &request,
        RunOptions::default()
            .on_event(&mut callback)
            .event_file(&event_file),
    );
    drop(callback);
    assert_eq!(result.status, STATUS_SUCCEEDED);
    assert_eq!(result.tool, "ocr");
    assert_eq!(result.tool_version, "0.1.0-fake");
    assert_eq!(result.metadata["doc_id"], "fake-doc");
    assert!(result.artifact("document_bundle").is_some());
    assert!(result.artifact("ocr_ir").is_some());
    assert!(result.artifact("ocr_raw").is_some());
    assert!(result.artifact("markdown").is_some());
    assert!(result.metrics["duration_ms"].is_number());
    assert!(!events.is_empty());
    let seqs: Vec<u64> = events.iter().map(|event| event.seq).collect();
    assert_eq!(seqs, (1..=events.len() as u64).collect::<Vec<_>>());
    assert!(events
        .iter()
        .any(|event| event.stage == "ocr" && event.state == "progress"));
    assert!(events
        .iter()
        .any(|event| event.stage == "run" && event.state == "done"));
    let file_events = read_events(&event_file).unwrap();
    assert_eq!(file_events.len(), events.len());
    assert_eq!(file_events.last().unwrap().stage, "run");
}

#[test]
fn ocr_derive_rebuilds_existing_bundle() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping OCR derive test");
        return;
    };
    let temp = TempDir::new("ocr-derive");
    let bundle_dir = temp.0.join("bundle");
    let source = temp.0.join("payload.json");
    write_dummy(&source, b"{}");
    let parsed = client.run(
        &ToolRequest::ocr_parse(&source, &bundle_dir).option("provider", "preparsed"),
        RunOptions::default(),
    );
    assert_eq!(parsed.status, STATUS_SUCCEEDED);
    let derive_request = ToolRequest::new("ocr.derive").input_path(&bundle_dir);
    let derived = client.run(&derive_request, RunOptions::default());
    assert_eq!(derived.status, STATUS_SUCCEEDED);
    assert_eq!(derived.tool, "ocr");
    assert!(derived.artifact("document_bundle").is_some());
}

#[test]
fn trans_translate_returns_artifacts_events_and_metrics() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping trans adapter test");
        return;
    };
    let temp = TempDir::new("trans");
    let pdf = temp.0.join("paper.pdf");
    write_dummy(&pdf, b"%PDF-1.4 fake");
    let output_dir = temp.0.join("out");
    let request = ToolRequest::trans_translate(&pdf, &output_dir)
        .option("source_lang", "en")
        .option("target_lang", "zh")
        .option("provider", "mock");
    let mut events: Vec<Event> = Vec::new();
    let mut callback = |event: &Event| events.push(event.clone());
    let result = client.run(&request, RunOptions::default().on_event(&mut callback));
    drop(callback);
    assert_eq!(result.status, STATUS_SUCCEEDED);
    assert_eq!(result.tool, "trans");
    assert_eq!(result.metadata["doc_id"], "fake-doc");
    assert_eq!(result.metadata["provider"], "mock");
    assert_eq!(result.metrics["tool_total_ms"], 12);
    assert!(result
        .warnings
        .iter()
        .any(|warning| warning.contains("synthetic warning")));
    assert!(result.artifact("translated_pdf").is_some());
    assert!(result.artifact("layout_json").is_some());
    assert!(result.artifact("translation_json").is_some());
    assert_eq!(result.artifacts_of("preview_png").len(), 1);
    assert!(events
        .iter()
        .any(|event| event.stage == "translate" && event.state == "progress"));
}

#[test]
fn trans_passes_api_key_via_env_and_uses_result_bundle_dir() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping trans secret/bundle test");
        return;
    };
    let temp = TempDir::new("trans-secret-bundle");
    let pdf = temp.0.join("paper.pdf");
    write_dummy(&pdf, b"%PDF-1.4 fake");
    let output_dir = temp.0.join("out");
    let bundle_dir = temp.0.join("actual_bundle");
    let request = ToolRequest::trans_translate(&pdf, &output_dir)
        .option("provider", "mock")
        .option("api_key", "sdk-secret-test")
        .option("bundle_dir", bundle_dir.to_string_lossy().into_owned());
    let result = client.run(&request, RunOptions::default());
    assert_eq!(result.status, STATUS_SUCCEEDED, "{:?}", result.error);
    let expected_bundle = bundle_dir.to_string_lossy().into_owned();
    assert_eq!(
        result.metadata["bundle_dir"].as_str(),
        Some(expected_bundle.as_str())
    );
    assert_eq!(
        std::fs::read_to_string(output_dir.join("env_api_key.txt")).unwrap(),
        "sdk-secret-test"
    );
}

#[test]
fn fetch_search_can_write_search_results_artifact() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping fetch search test");
        return;
    };
    let temp = TempDir::new("search");
    let output_dir = temp.0.join("out");
    let request = ToolRequest::fetch_search("federated search")
        .option("limit", 5)
        .output_dir(&output_dir);
    let result = client.run(&request, RunOptions::default());
    assert_eq!(result.status, STATUS_SUCCEEDED);
    assert_eq!(result.tool, "fetch");
    assert_eq!(result.metadata["query"], "federated search");
    assert!(result.artifact("search_results_json").is_some());
    assert!(output_dir.join("search.json").is_file());
}

#[test]
fn fetch_partial_and_failed_statuses_are_protocol_envelopes() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping fetch fetch test");
        return;
    };
    let temp = TempDir::new("fetch");
    let output_dir = temp.0.join("out");
    let partial_request =
        ToolRequest::fetch_fetch(&["ok".to_string(), "fail".to_string()], &output_dir);
    let partial = client.run(&partial_request, RunOptions::default());
    assert_eq!(partial.status, STATUS_PARTIAL);
    assert_eq!(partial.metadata["total"], 1 + 1);
    assert_eq!(partial.metadata["succeeded"], 1);
    assert_eq!(partial.metadata["failed"], 1);
    assert!(partial.artifact("source_pdf").is_some());
    assert!(!partial.warnings.is_empty());

    let failed_request = ToolRequest::fetch_fetch(&["fail".to_string()], &output_dir);
    let failed = client.run(&failed_request, RunOptions::default());
    assert_eq!(failed.status, STATUS_FAILED);
    assert_eq!(failed.error.as_ref().unwrap().code, "not_entitled");
}

#[test]
fn fetch_render_export_and_doctor_work() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping fetch extras test");
        return;
    };
    let temp = TempDir::new("fetch-extra");
    let rendered_dir = temp.0.join("rendered");
    let render_request = ToolRequest::new("fetch.render_pdf")
        .input_string("target", "10.1000/fake")
        .output_dir(&rendered_dir);
    let rendered = client.run(&render_request, RunOptions::default());
    assert_eq!(rendered.status, STATUS_SUCCEEDED);
    assert_eq!(
        rendered
            .artifact("generated_pdf")
            .unwrap()
            .sha256
            .as_deref(),
        Some("rendersha")
    );

    let bundle_dir = temp.0.join("bundle");
    let export_request = ToolRequest::new("fetch.export_paperforge")
        .input_value("identifiers", vec!["10.1000/ok"])
        .output_dir(&bundle_dir);
    let exported = client.run(&export_request, RunOptions::default());
    assert_eq!(exported.status, STATUS_SUCCEEDED);
    assert!(exported.artifact("paperforge_bundle").is_some());
    assert!(exported.artifact("paperforge_manifest").is_some());
    assert!(exported.artifact("source_pdf").is_some());
    assert!(exported.artifact("canonical_json").is_some());
    assert!(exported.artifact("ocr_payload").is_some());

    let doctor = client.run(&ToolRequest::new("fetch.doctor"), RunOptions::default());
    assert_eq!(doctor.status, STATUS_SUCCEEDED);
    assert_eq!(doctor.metadata["ok"], true);
}

#[test]
fn missing_tool_and_invalid_options_return_failed_results() {
    let missing = PaperForgeClient::with_config(
        ClientConfig::new().with_ocr_binary("definitely-not-a-real-paperforge-binary"),
    );
    let capability = missing.capability("ocr").unwrap();
    assert!(!capability.available);
    let request = ToolRequest::new("ocr.parse").input_path("paper.pdf");
    let result = missing.run(&request, RunOptions::default());
    assert_eq!(result.status, STATUS_FAILED);
    assert_eq!(result.error.as_ref().unwrap().code, "not_installed");

    let Some(client) = fake_client() else {
        return;
    };
    let temp = TempDir::new("invalid");
    let pdf = temp.0.join("paper.pdf");
    write_dummy(&pdf, b"%PDF-1.4 fake");
    let request =
        ToolRequest::trans_translate(&pdf, temp.0.join("out")).option("bogus_option", true);
    let result = client.run(&request, RunOptions::default());
    assert_eq!(result.status, STATUS_FAILED);
    assert_eq!(result.error.as_ref().unwrap().code, "invalid_input");
}

#[test]
fn cancellation_marks_result_cancelled() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping cancellation test");
        return;
    };
    let temp = TempDir::new("cancel");
    let request = ToolRequest::fetch_fetch(&["sleep".to_string()], temp.0.join("out"));
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        flag.store(true, Ordering::Relaxed);
    });
    let result = client.run(
        &request,
        RunOptions::default()
            .cancel(cancel)
            .timeout(Duration::from_secs(10)),
    );
    handle.join().unwrap();
    assert_eq!(result.status, STATUS_CANCELLED);
    assert_eq!(result.error.as_ref().unwrap().code, "cancelled");
}
