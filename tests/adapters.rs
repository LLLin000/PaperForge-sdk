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
    assert!(capabilities["ocr"]
        .operations
        .contains(&"ocr.providers".to_string()));
    assert!(capabilities["ocr"]
        .operations
        .contains(&"ocr.doctor".to_string()));
    assert!(capabilities["trans"]
        .operations
        .contains(&"trans.translate".to_string()));
    assert!(capabilities["trans"]
        .operations
        .contains(&"trans.doctor".to_string()));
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
            capabilities["fetch"].operations.contains(&op.to_string()),
            "missing fetch operation: {op}"
        );
    }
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
fn ocr_doctor_reports_runtime_status() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping OCR doctor test");
        return;
    };
    let request = ToolRequest::new("ocr.doctor");
    let result = client.run(&request, RunOptions::default());
    assert_eq!(result.status, STATUS_SUCCEEDED);
    assert_eq!(result.tool, "ocr");
    assert_eq!(result.metadata["status"], "ok");
    assert_eq!(result.metadata["version"], "0.1.0-fake");
}

#[test]
fn ocr_providers_reports_unified_provider_status() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping OCR providers test");
        return;
    };
    let request = ToolRequest::new("ocr.providers");
    let mut events: Vec<Event> = Vec::new();
    let mut callback = |event: &Event| events.push(event.clone());
    let result = client.run(&request, RunOptions::default().on_event(&mut callback));
    drop(callback);
    assert_eq!(result.status, STATUS_SUCCEEDED);
    assert_eq!(result.tool, "ocr");
    let providers = result.metadata["providers"].as_array().unwrap();
    assert_eq!(providers.len(), 2);
    assert_eq!(providers[0]["name"], "paddleocr");
    assert_eq!(providers[0]["state"], "auth_required");
    assert_eq!(providers[1]["state"], "ready");
    assert!(events
        .iter()
        .any(|event| event.stage == "providers" && event.state == "done"));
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

#[test]
fn trans_doctor_reports_ok_and_degraded_status() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping trans doctor test");
        return;
    };
    let temp = TempDir::new("trans-doctor");
    let out_dir = temp.0.join("out");
    let request = ToolRequest::new("trans.doctor")
        .option("config_path", "cfg.toml")
        .option("base_url", "https://api.example.invalid/v1")
        .option("model", "gpt-test")
        .option("output", out_dir.to_string_lossy().into_owned());
    let ok = client.run(&request, RunOptions::default());
    assert_eq!(ok.status, STATUS_SUCCEEDED, "{:?}", ok.error);
    assert_eq!(ok.tool, "trans");
    assert_eq!(ok.metadata["ok"], true);
    assert_eq!(ok.metadata["config"], "cfg.toml");
    assert_eq!(ok.metadata["base_url"], "https://api.example.invalid/v1");
    assert_eq!(ok.metadata["model"], "gpt-test");
    assert_eq!(
        ok.metadata["output"].as_str(),
        Some(out_dir.to_string_lossy().as_ref())
    );

    let degraded_client = PaperForgeClient::with_config(
        ClientConfig::new().with_trans_command(fake_command("trans-degraded").unwrap()),
    );
    let degraded = degraded_client.run(&ToolRequest::new("trans.doctor"), RunOptions::default());
    assert_eq!(degraded.status, STATUS_FAILED);
    let err = degraded.error.as_ref().unwrap();
    assert_eq!(err.code, "config_error");
    assert_eq!(degraded.metadata["ok"], false);
    assert_eq!(degraded.metadata["issues"][0], "missing api key");
}

#[test]
fn ocr_parse_uses_provider_config_file_and_cleans_up_temp_file() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping ocr provider-config-file test");
        return;
    };
    let temp = TempDir::new("ocr-cfg-file");
    let source = temp.0.join("payload.json");
    write_dummy(&source, b"{}");
    let bundle_dir = temp.0.join("bundle");
    let secret = "super-secret-ocr-token-123";
    let request = ToolRequest::ocr_parse(&source, &bundle_dir)
        .option("provider", "preparsed")
        .option("provider_config", serde_json::json!({ "token": secret }));
    let result = client.run(&request, RunOptions::default());
    assert_eq!(result.status, STATUS_SUCCEEDED, "{:?}", result.error);

    let inv: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(bundle_dir.join("ocr_invocation.json")).unwrap())
            .unwrap();
    let argv: Vec<&str> = inv["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(argv.contains(&"--cancel-stdin"), "argv: {argv:?}");
    assert!(argv.contains(&"--provider-config-file"), "argv: {argv:?}");
    assert!(!argv.contains(&"--provider-config"), "argv: {argv:?}");
    assert!(
        argv.iter().all(|arg| !arg.contains(secret)),
        "secret leaked into argv: {argv:?}"
    );
    assert_eq!(inv["provider_config_payload"]["token"], secret);
    let cfg_path = PathBuf::from(inv["provider_config_file"].as_str().unwrap());
    assert!(
        !cfg_path.exists(),
        "temp provider config file was not removed: {}",
        cfg_path.display()
    );
}

#[test]
fn ocr_parse_falls_back_on_legacy_cli() {
    let Some(cmd) = fake_command("ocr-legacy") else {
        eprintln!("python not available; skipping legacy ocr test");
        return;
    };
    let client = PaperForgeClient::with_config(ClientConfig::new().with_ocr_command(cmd));
    let temp = TempDir::new("ocr-legacy");
    let source = temp.0.join("payload.json");
    write_dummy(&source, b"{}");
    let bundle_dir = temp.0.join("bundle");
    let request = ToolRequest::ocr_parse(&source, &bundle_dir)
        .option("provider", "preparsed")
        .option(
            "provider_config",
            serde_json::json!({ "token": "legacy-tok" }),
        );
    let result = client.run(&request, RunOptions::default());
    assert_eq!(result.status, STATUS_SUCCEEDED, "{:?}", result.error);

    let inv: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(bundle_dir.join("ocr_invocation.json")).unwrap())
            .unwrap();
    let argv: Vec<&str> = inv["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(!argv.contains(&"--cancel-stdin"), "argv: {argv:?}");
    assert!(argv.contains(&"--provider-config"), "argv: {argv:?}");
    assert!(!argv.contains(&"--provider-config-file"), "argv: {argv:?}");
}

#[test]
fn ocr_parse_graceful_cancel_via_cancel_stdin_exit_130() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping ocr cancel-stdin test");
        return;
    };
    let temp = TempDir::new("ocr-cancel-stdin");
    let source = temp.0.join("wait_cancel.pdf");
    write_dummy(&source, b"%PDF-1.4 fake");
    let bundle_dir = temp.0.join("bundle");
    let request = ToolRequest::ocr_parse(&source, &bundle_dir).option("provider", "preparsed");
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let mut events: Vec<Event> = Vec::new();
    let mut callback = |event: &Event| {
        if event.payload.get("legacy_event").and_then(|v| v.as_str()) == Some("ocr_progress")
            && event.payload.get("state").and_then(|v| v.as_str()) == Some("submitted")
        {
            flag.store(true, Ordering::Relaxed);
        }
        events.push(event.clone());
    };
    let result = client.run(
        &request,
        RunOptions::default()
            .on_event(&mut callback)
            .cancel(cancel)
            .timeout(Duration::from_secs(10)),
    );
    drop(callback);
    assert_eq!(result.status, STATUS_CANCELLED, "{:?}", result.error);
    assert_eq!(result.error.as_ref().unwrap().code, "cancelled");
    assert!(
        events.iter().any(
            |event| event.payload.get("legacy_event").and_then(|v| v.as_str())
                == Some("ocr_cancelled")
        ),
        "expected graceful ocr_cancelled event before exit 130; got {events:?}"
    );
}

#[test]
fn ocr_parse_consistency_failure_exit_2_maps_to_verification_failed() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping ocr consistency failure test");
        return;
    };
    let temp = TempDir::new("ocr-inconsistent");
    let source = temp.0.join("inconsistent.json");
    write_dummy(&source, b"{}");
    let bundle_dir = temp.0.join("bundle");
    let request = ToolRequest::ocr_parse(&source, &bundle_dir).option("provider", "preparsed");
    let result = client.run(&request, RunOptions::default());
    assert_eq!(result.status, STATUS_FAILED);
    let err = result.error.as_ref().unwrap();
    assert_eq!(err.code, "verification_failed");
    assert_eq!(
        err.details["consistency_errors"],
        serde_json::json!(["block order mismatch on page 1"])
    );
    assert_eq!(result.metadata["consistency_passed"], false);
    assert_eq!(
        result.metadata["consistency_errors"],
        serde_json::json!(["block order mismatch on page 1"])
    );
    assert!(result
        .warnings
        .contains(&"block order mismatch on page 1".to_string()));
}

#[test]
fn ocr_providers_rejects_non_array_providers() {
    let Some(cmd) = fake_command("ocr-bad-providers") else {
        eprintln!("python not available; skipping ocr bad providers test");
        return;
    };
    let client = PaperForgeClient::with_config(ClientConfig::new().with_ocr_command(cmd));
    let result = client.run(&ToolRequest::new("ocr.providers"), RunOptions::default());
    assert_eq!(result.status, STATUS_FAILED);
    let err = result.error.as_ref().unwrap();
    assert_eq!(err.code, "internal");
    assert!(err.message.contains("array"), "unexpected error: {err:?}");
}

#[test]
fn trans_translate_uses_ocr_config_file_and_cleans_up_temp_file() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping trans ocr-config-file test");
        return;
    };
    let temp = TempDir::new("trans-ocr-cfg-file");
    let pdf = temp.0.join("paper.pdf");
    write_dummy(&pdf, b"%PDF-1.4 fake");
    let output_dir = temp.0.join("out");
    let secret = "super-secret-trans-ocr-token-456";
    let request = ToolRequest::trans_translate(&pdf, &output_dir)
        .option("provider", "mock")
        .option(
            "ocr_provider_config",
            serde_json::json!({ "token": secret }),
        );
    let result = client.run(&request, RunOptions::default());
    assert_eq!(result.status, STATUS_SUCCEEDED, "{:?}", result.error);

    let inv: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(output_dir.join("trans_invocation.json")).unwrap(),
    )
    .unwrap();
    let argv: Vec<&str> = inv["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(argv.contains(&"--ocr-config-file"), "argv: {argv:?}");
    assert!(!argv.contains(&"--ocr-config"), "argv: {argv:?}");
    assert!(
        argv.iter().all(|arg| !arg.contains(secret)),
        "secret leaked into argv: {argv:?}"
    );
    assert_eq!(inv["ocr_config_payload"]["token"], secret);
    let cfg_path = PathBuf::from(inv["ocr_config_file"].as_str().unwrap());
    assert!(
        !cfg_path.exists(),
        "temp ocr config file was not removed: {}",
        cfg_path.display()
    );
}

#[test]
fn trans_translate_falls_back_on_legacy_cli() {
    let Some(cmd) = fake_command("trans-legacy") else {
        eprintln!("python not available; skipping trans legacy test");
        return;
    };
    let client = PaperForgeClient::with_config(ClientConfig::new().with_trans_command(cmd));
    let temp = TempDir::new("trans-legacy");
    let pdf = temp.0.join("paper.pdf");
    write_dummy(&pdf, b"%PDF-1.4 fake");
    let output_dir = temp.0.join("out");
    let request = ToolRequest::trans_translate(&pdf, &output_dir)
        .option("provider", "mock")
        .option(
            "ocr_provider_config",
            serde_json::json!({ "token": "legacy-tok" }),
        );
    let result = client.run(&request, RunOptions::default());
    assert_eq!(result.status, STATUS_SUCCEEDED, "{:?}", result.error);

    let inv: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(output_dir.join("trans_invocation.json")).unwrap(),
    )
    .unwrap();
    let argv: Vec<&str> = inv["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(argv.contains(&"--ocr-config"), "argv: {argv:?}");
    assert!(!argv.contains(&"--ocr-config-file"), "argv: {argv:?}");
}

#[test]
fn fetch_graceful_cancel_via_cancel_stdin_exit_130_and_no_config() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping fetch cancel-stdin test");
        return;
    };
    let temp = TempDir::new("fetch-cancel-stdin");
    let output_dir = temp.0.join("out");
    let request = ToolRequest::fetch_fetch(&["wait_cancel".to_string()], &output_dir)
        .option("no_config", true);
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let mut events: Vec<Event> = Vec::new();
    let mut callback = |event: &Event| {
        if event.stage == "fetch" && event.state == "progress" {
            flag.store(true, Ordering::Relaxed);
        }
        events.push(event.clone());
    };
    let result = client.run(
        &request,
        RunOptions::default()
            .on_event(&mut callback)
            .cancel(cancel)
            .timeout(Duration::from_secs(10)),
    );
    drop(callback);
    assert_eq!(result.status, STATUS_CANCELLED, "{:?}", result.error);
    assert_eq!(result.error.as_ref().unwrap().code, "cancelled");
    assert!(events
        .iter()
        .any(|event| event.stage == "fetch" && event.state == "progress"));

    let inv: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(output_dir.join("fetch_invocation.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(inv["no_config"], true);
    let argv: Vec<&str> = inv["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(argv.contains(&"--cancel-stdin"), "argv: {argv:?}");

    // Verify no_config also reaches fetch.doctor and fetch.render_pdf with --cancel-stdin
    let doctor = client.run(
        &ToolRequest::new("fetch.doctor").option("no_config", true),
        RunOptions::default(),
    );
    assert_eq!(doctor.status, STATUS_SUCCEEDED);
    assert_eq!(doctor.metadata["no_config"], true);
    assert_eq!(doctor.metadata["browser_detected"], true);
    assert_eq!(doctor.metadata["widget_available"], true);

    let rendered = client.run(
        &ToolRequest::new("fetch.render_pdf")
            .input_string("target", "10.1000/fake")
            .output_dir(temp.0.join("pdf"))
            .option("no_config", true),
        RunOptions::default(),
    );
    assert_eq!(rendered.status, STATUS_SUCCEEDED);
    assert_eq!(rendered.metadata["no_config"], true);
    assert_eq!(rendered.metadata["cancel_stdin"], true);

    // Verify fetch.search also cancels gracefully via --cancel-stdin (exit 130)
    let search_cancel = Arc::new(AtomicBool::new(false));
    let search_flag = search_cancel.clone();
    let handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(150));
        search_flag.store(true, Ordering::Relaxed);
    });
    let search_res = client.run(
        &ToolRequest::fetch_search("wait_cancel").option("no_config", true),
        RunOptions::default()
            .cancel(search_cancel)
            .timeout(Duration::from_secs(10)),
    );
    handle.join().unwrap();
    assert_eq!(
        search_res.status, STATUS_CANCELLED,
        "{:?}",
        search_res.error
    );
    assert_eq!(search_res.error.as_ref().unwrap().code, "cancelled");
}

#[test]
fn fetch_legacy_cli_skips_new_flags_and_falls_back_for_schools() {
    let Some(cmd) = fake_command("fetch-legacy") else {
        eprintln!("python not available; skipping legacy fetch test");
        return;
    };
    let client = PaperForgeClient::with_config(ClientConfig::new().with_fetch_command(cmd));
    let temp = TempDir::new("fetch-legacy");
    let output_dir = temp.0.join("out");

    let fetched = client.run(
        &ToolRequest::fetch_fetch(&["ok".to_string()], &output_dir).option("no_config", true),
        RunOptions::default(),
    );
    assert_eq!(fetched.status, STATUS_SUCCEEDED, "{:?}", fetched.error);
    let inv: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(output_dir.join("fetch_invocation.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(inv["no_config"], false);
    let argv: Vec<&str> = inv["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(!argv.contains(&"--cancel-stdin"), "argv: {argv:?}");

    let schools = client.run(
        &ToolRequest::new("fetch.schools")
            .option("query", "zju")
            .option("no_config", true),
        RunOptions::default(),
    );
    assert_eq!(schools.status, STATUS_SUCCEEDED, "{:?}", schools.error);
    assert_eq!(schools.metadata["count"], 1);
    assert_eq!(schools.metadata["schools"][0]["id"], "zju");
    assert_eq!(schools.metadata["schools"][0]["source"], "config-fallback");
}

#[test]
fn fetch_batch_streams_progress_collects_artifacts_and_supports_cancel() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping fetch.batch test");
        return;
    };
    let temp = TempDir::new("fetch-batch");
    let queue = temp.0.join("dois.txt");
    fs::write(&queue, "10.1000/one\nfail\n").unwrap();
    let output_dir = temp.0.join("out");
    let mut events: Vec<Event> = Vec::new();
    let mut callback = |event: &Event| events.push(event.clone());

    let request = ToolRequest::new("fetch.batch")
        .input_path(&queue)
        .output_dir(&output_dir)
        .option("job_id", "batch-42")
        .option("name", "test-batch")
        .option("ensure_pdf", true)
        .option("no_config", true);
    let result = client.run(&request, RunOptions::default().on_event(&mut callback));
    drop(callback);
    assert_eq!(result.status, STATUS_PARTIAL, "{:?}", result.error);
    assert_eq!(result.metadata["total"], 2);
    assert_eq!(result.metadata["succeeded"], 1);
    assert_eq!(result.metadata["failed"], 1);
    assert_eq!(result.metadata["job_id"], "batch-42");
    assert!(result.artifact("source_pdf").is_some());
    assert_eq!(
        events
            .iter()
            .filter(|e| e.stage == "batch" && e.state == "progress")
            .count(),
        2
    );
    let inv: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(output_dir.join("batch_invocation.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(inv["no_config"], true);
    let argv: Vec<&str> = inv["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(argv.contains(&"--cancel-stdin"), "argv: {argv:?}");
    assert!(argv.contains(&"--jsonl"), "argv: {argv:?}");

    // Graceful cancel on batch --resume wait_cancel
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let mut cancel_cb = |event: &Event| {
        if event.stage == "batch" && event.state == "progress" {
            flag.store(true, Ordering::Relaxed);
        }
    };
    let cancelled = client.run(
        &ToolRequest::new("fetch.batch")
            .option("resume", "wait_cancel")
            .output_dir(temp.0.join("out-cancel")),
        RunOptions::default()
            .on_event(&mut cancel_cb)
            .cancel(cancel)
            .timeout(Duration::from_secs(10)),
    );
    assert_eq!(cancelled.status, STATUS_CANCELLED, "{:?}", cancelled.error);
    assert_eq!(cancelled.error.as_ref().unwrap().code, "cancelled");
}

#[test]
fn fetch_jobs_sessions_unlock_schools_and_export_citations_work() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping fetch P2 operations test");
        return;
    };
    let temp = TempDir::new("fetch-p2");

    // fetch.jobs list & control
    let jobs_list = client.run(
        &ToolRequest::new("fetch.jobs")
            .option("action", "list")
            .option("no_config", true),
        RunOptions::default(),
    );
    assert_eq!(jobs_list.status, STATUS_SUCCEEDED, "{:?}", jobs_list.error);
    assert_eq!(jobs_list.metadata["action"], "list");
    assert_eq!(jobs_list.metadata["count"], 1);
    assert_eq!(jobs_list.metadata["jobs"][0]["job_id"], "job-1");
    assert_eq!(jobs_list.metadata["jobs"][0]["no_config"], true);

    let jobs_retry = client.run(
        &ToolRequest::new("fetch.jobs")
            .option("action", "retry_failed")
            .option("job_id", "job-1")
            .option("use_daemon", true)
            .option("daemon_addr", "127.0.0.1:18737"),
        RunOptions::default(),
    );
    assert_eq!(
        jobs_retry.status, STATUS_SUCCEEDED,
        "{:?}",
        jobs_retry.error
    );
    assert_eq!(jobs_retry.metadata["action"], "retry-failed");
    assert_eq!(jobs_retry.metadata["job_id"], "job-1");
    assert_eq!(jobs_retry.metadata["use_daemon"], true);

    let jobs_missing_id = client.run(
        &ToolRequest::new("fetch.jobs").option("action", "pause"),
        RunOptions::default(),
    );
    assert_eq!(jobs_missing_id.status, STATUS_FAILED);
    assert_eq!(
        jobs_missing_id.error.as_ref().unwrap().code,
        "invalid_input"
    );

    // fetch.sessions
    let sessions = client.run(
        &ToolRequest::new("fetch.sessions")
            .option("local", true)
            .option("no_config", true),
        RunOptions::default(),
    );
    assert_eq!(sessions.status, STATUS_SUCCEEDED, "{:?}", sessions.error);
    assert_eq!(sessions.metadata["local"], true);
    assert_eq!(sessions.metadata["no_config"], true);
    assert_eq!(sessions.metadata["entries"].as_array().unwrap().len(), 1);

    // fetch.unlock success + failure
    let unlock_ok = client.run(
        &ToolRequest::new("fetch.unlock")
            .option("channel", "webvpn")
            .option("timeout_secs", 60)
            .option("no_config", true),
        RunOptions::default(),
    );
    assert_eq!(unlock_ok.status, STATUS_SUCCEEDED, "{:?}", unlock_ok.error);
    assert_eq!(unlock_ok.metadata["ok"], true);
    assert_eq!(unlock_ok.metadata["channel"], "webvpn");
    assert_eq!(unlock_ok.metadata["no_config"], true);

    let unlock_fail = client.run(
        &ToolRequest::new("fetch.unlock").option("doi", "10.1000/not-entitled"),
        RunOptions::default(),
    );
    assert_eq!(unlock_fail.status, STATUS_FAILED);
    assert_eq!(unlock_fail.error.as_ref().unwrap().code, "not_entitled");

    let unlock_empty = client.run(&ToolRequest::new("fetch.unlock"), RunOptions::default());
    assert_eq!(unlock_empty.status, STATUS_FAILED);
    assert_eq!(unlock_empty.error.as_ref().unwrap().code, "invalid_input");

    // fetch.schools (modern top-level subcommand)
    let schools_all = client.run(
        &ToolRequest::new("fetch.schools").option("no_config", true),
        RunOptions::default(),
    );
    assert_eq!(
        schools_all.status, STATUS_SUCCEEDED,
        "{:?}",
        schools_all.error
    );
    assert_eq!(schools_all.metadata["count"], 3);
    assert_eq!(schools_all.metadata["schools"][0]["source"], "top-level");
    assert_eq!(schools_all.metadata["schools"][0]["no_config"], true);

    let schools_filtered = client.run(
        &ToolRequest::new("fetch.schools").option("query", "ezproxy"),
        RunOptions::default(),
    );
    assert_eq!(schools_filtered.status, STATUS_SUCCEEDED);
    assert_eq!(schools_filtered.metadata["count"], 1);
    assert_eq!(
        schools_filtered.metadata["schools"][0]["id"],
        "ezproxy_generic"
    );

    // fetch.export_citations (file artifact + stdout content)
    let cit_dir = temp.0.join("citations");
    let exported_file = client.run(
        &ToolRequest::new("fetch.export_citations")
            .input_value("identifiers", vec!["10.1000/ok"])
            .option("format", "ris")
            .option("no_config", true)
            .output_dir(&cit_dir),
        RunOptions::default(),
    );
    assert_eq!(
        exported_file.status, STATUS_SUCCEEDED,
        "{:?}",
        exported_file.error
    );
    assert_eq!(exported_file.metadata["format"], "ris");
    let cit_artifact = exported_file.artifact("citations").unwrap();
    assert_eq!(
        cit_artifact.media_type,
        "application/x-research-info-systems"
    );
    assert!(fs::read_to_string(&cit_artifact.path)
        .unwrap()
        .contains("DO  - 10.1000/ok"));

    let exported_stdout = client.run(
        &ToolRequest::new("fetch.export_citations")
            .input_value("identifiers", vec!["10.1000/ok"])
            .option("format", "bib"),
        RunOptions::default(),
    );
    assert_eq!(
        exported_stdout.status, STATUS_SUCCEEDED,
        "{:?}",
        exported_stdout.error
    );
    assert!(exported_stdout.artifacts.is_empty());
    assert!(exported_stdout.metadata["content"]
        .as_str()
        .unwrap()
        .contains("@article{fake2026"));

    let bad_format = client.run(
        &ToolRequest::new("fetch.export_citations")
            .input_value("identifiers", vec!["10.1000/ok"])
            .option("format", "yaml"),
        RunOptions::default(),
    );
    assert_eq!(bad_format.status, STATUS_FAILED);
    assert_eq!(bad_format.error.as_ref().unwrap().code, "invalid_input");
}
