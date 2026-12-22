use paperforge_sdk::{
    read_events, ArtifactHashMode, ClientConfig, Event, PaperForgeClient, RunContext, RunOptions,
    RunResult, SdkError, ToolAdapter, ToolCapability, ToolCommand, ToolRequest, EVENT_STATE_DONE,
    PROTOCOL_VERSION, STATUS_CANCELLED, STATUS_FAILED, STATUS_PARTIAL, STATUS_SUCCEEDED,
};
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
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
        .contains(&"trans.render".to_string()));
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
fn trans_translate_forwards_cache_in_out_and_surfaces_artifact() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping trans cache test");
        return;
    };
    let temp = TempDir::new("trans-cache-io");
    let pdf = temp.0.join("paper.pdf");
    write_dummy(&pdf, b"%PDF-1.4 fake");
    let output_dir = temp.0.join("out");
    let cache_in = temp.0.join("cache_in.json");
    write_dummy(&cache_in, b"{}");
    let cache_out = temp.0.join("trans-cache.zh.json");

    let request = ToolRequest::trans_translate(&pdf, &output_dir)
        .option("provider", "mock")
        .option("layout_only", true)
        .option("cache_in", cache_in.to_string_lossy().into_owned())
        .option("cache_out", cache_out.to_string_lossy().into_owned());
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
    assert!(argv.contains(&"--cache-in"), "argv: {argv:?}");
    assert!(argv.contains(&"--cache-out"), "argv: {argv:?}");
    let cache_artifact = result
        .artifact("translation_cache")
        .expect("expected translation_cache artifact");
    assert_eq!(cache_artifact.media_type, "application/json");
    assert_eq!(cache_artifact.path, cache_out);
    assert!(result.metadata["cache_out"].as_str().is_some());
    assert!(result.artifact("translated_pdf").is_none());

    // Missing cache_in fails early with not_found.
    let missing_req = ToolRequest::trans_translate(&pdf, &output_dir).option(
        "cache_in",
        temp.0
            .join("does_not_exist.json")
            .to_string_lossy()
            .into_owned(),
    );
    let missing = client.run(&missing_req, RunOptions::default());
    assert_eq!(missing.status, STATUS_FAILED);
    assert_eq!(missing.error.as_ref().unwrap().code, "not_found");
}

#[test]
fn trans_render_writes_pdf_and_returns_summary_metrics() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping trans render test");
        return;
    };
    let temp = TempDir::new("trans-render");
    let pdf = temp.0.join("paper.pdf");
    write_dummy(&pdf, b"%PDF-1.4 fake");
    let bundle_dir = temp.0.join("bundle");
    fs::create_dir_all(&bundle_dir).unwrap();
    let cache_path = temp.0.join("trans-cache.zh.json");
    write_dummy(&cache_path, br#"{"schema_version":1,"entries":{}}"#);
    let out_dir = temp.0.join("render_out");

    let mut events: Vec<Event> = Vec::new();
    let mut callback = |event: &Event| events.push(event.clone());
    let request = ToolRequest::trans_render(&pdf, &bundle_dir, &cache_path, &out_dir)
        .option("source_lang", "en")
        .option("target_lang", "zh")
        .option("provider", "mock");
    let result = client.run(&request, RunOptions::default().on_event(&mut callback));
    drop(callback);
    assert_eq!(result.status, STATUS_SUCCEEDED, "{:?}", result.error);
    assert_eq!(result.tool, "trans");
    let pdf_artifact = result
        .artifact("translated_pdf")
        .expect("expected translated_pdf artifact");
    assert_eq!(pdf_artifact.media_type, "application/pdf");
    assert_eq!(pdf_artifact.path, out_dir.join("rendered.pdf"));
    assert_eq!(result.metadata["ok"], true);
    assert_eq!(result.metadata["pages"], 1);
    assert_eq!(result.metadata["cache_hit"], 2);
    assert_eq!(result.metadata["cache_missing"], 0);
    assert_eq!(result.metrics["tool_total_ms"], 7);
    assert_eq!(result.metrics["pages"], 1);
    assert!(events
        .iter()
        .any(|event| event.stage == "render" && event.state == "started"));
    assert!(events
        .iter()
        .any(|event| event.stage == "render" && event.state == "done"));

    // Cache miss surfaces warning cleanly.
    let miss_cache = temp.0.join("missing_cache.json");
    write_dummy(&miss_cache, br#"{"schema_version":1,"entries":{}}"#);
    let explicit_pdf = temp.0.join("custom.pdf");
    let miss_req = ToolRequest::new("trans.render")
        .input_path(&pdf)
        .option("bundle_dir", bundle_dir.to_string_lossy().into_owned())
        .option("cache", miss_cache.to_string_lossy().into_owned())
        .option("output_pdf", explicit_pdf.to_string_lossy().into_owned());
    let miss_res = client.run(&miss_req, RunOptions::default());
    assert_eq!(miss_res.status, STATUS_SUCCEEDED, "{:?}", miss_res.error);
    assert_eq!(miss_res.metadata["cache_missing"], 1);
    assert_eq!(
        miss_res.artifact("translated_pdf").unwrap().path,
        explicit_pdf
    );
    assert!(miss_res
        .warnings
        .iter()
        .any(|w| w.contains("missed 1 unit(s)")));

    // Unknown option and missing bundle/cache map to invalid_input / not_found.
    let bad_opt = client.run(
        &ToolRequest::trans_render(&pdf, &bundle_dir, &cache_path, &out_dir)
            .option("bogus_flag", true),
        RunOptions::default(),
    );
    assert_eq!(bad_opt.status, STATUS_FAILED);
    assert_eq!(bad_opt.error.as_ref().unwrap().code, "invalid_input");

    let missing_cache = client.run(
        &ToolRequest::trans_render(&pdf, &bundle_dir, temp.0.join("nope.json"), &out_dir),
        RunOptions::default(),
    );
    assert_eq!(missing_cache.status, STATUS_FAILED);
    assert_eq!(missing_cache.error.as_ref().unwrap().code, "not_found");
}

#[test]
fn trans_translate_and_render_forward_font_preset() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping trans font_preset test");
        return;
    };
    let temp = TempDir::new("trans-font-preset");
    let pdf = temp.0.join("paper.pdf");
    write_dummy(&pdf, b"%PDF-1.4 fake");
    let bundle_dir = temp.0.join("bundle");
    fs::create_dir_all(&bundle_dir).unwrap();
    let cache_path = temp.0.join("trans-cache.zh.json");
    write_dummy(&cache_path, br#"{"schema_version":1,"entries":{}}"#);
    let out_dir = temp.0.join("out");

    let tr_req = ToolRequest::trans_translate(&pdf, &out_dir)
        .option("provider", "mock")
        .option("layout_only", true)
        .option("font_preset", "editorial_serif");
    let tr_res = client.run(&tr_req, RunOptions::default());
    assert_eq!(tr_res.status, STATUS_SUCCEEDED, "{:?}", tr_res.error);
    let inv: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(out_dir.join("trans_invocation.json")).unwrap())
            .unwrap();
    let argv: Vec<&str> = inv["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let idx = argv
        .iter()
        .position(|&a| a == "--font-preset")
        .expect("expected --font-preset in translate argv");
    assert_eq!(argv.get(idx + 1).copied(), Some("editorial_serif"));

    let render_req = ToolRequest::trans_render(&pdf, &bundle_dir, &cache_path, &out_dir)
        .option("font_preset", "modern_sans");
    let render_res = client.run(&render_req, RunOptions::default());
    assert_eq!(
        render_res.status, STATUS_SUCCEEDED,
        "{:?}",
        render_res.error
    );
    assert_eq!(render_res.metadata["font_preset"], "modern_sans");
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

struct CountingAdapter {
    name: String,
    version: String,
    operations: Vec<String>,
    probes: Arc<AtomicUsize>,
    available: Arc<AtomicBool>,
}

impl CountingAdapter {
    fn new(name: &str, op: &str, probes: Arc<AtomicUsize>, available: Arc<AtomicBool>) -> Self {
        Self {
            name: name.to_string(),
            version: "1.2.3-custom".to_string(),
            operations: vec![op.to_string()],
            probes,
            available,
        }
    }
}

impl ToolAdapter for CountingAdapter {
    fn tool_name(&self) -> &str {
        &self.name
    }

    fn capability(&self) -> ToolCapability {
        self.probes.fetch_add(1, Ordering::SeqCst);
        ToolCapability {
            protocol_version: PROTOCOL_VERSION.to_string(),
            tool: self.name.clone(),
            tool_version: self.version.clone(),
            operations: self.operations.clone(),
            available: self.available.load(Ordering::SeqCst),
            supports_progress: true,
            supports_cancel: true,
            details: Map::new(),
        }
    }

    fn run(&self, request: &ToolRequest, ctx: &mut RunContext<'_>) -> Result<RunResult, SdkError> {
        let mut payload = Map::new();
        payload.insert(
            "operation".to_string(),
            Value::String(request.operation.clone()),
        );
        ctx.emit("echo", EVENT_STATE_DONE, payload);
        let mut metadata = Map::new();
        if let Some(msg) = request.input.get("message") {
            metadata.insert("echo".to_string(), msg.clone());
        }
        metadata.insert("env_count".to_string(), Value::from(ctx.envs.len() as u64));
        if let Some(cwd) = ctx.cwd.as_deref() {
            metadata.insert(
                "cwd".to_string(),
                Value::String(cwd.to_string_lossy().into_owned()),
            );
        }
        Ok(ctx.finish_ok(Vec::new(), Map::new(), Vec::new(), metadata))
    }
}

#[test]
fn client_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<PaperForgeClient>();
}

#[test]
fn custom_tool_adapter_registration_and_execution() {
    let probes = Arc::new(AtomicUsize::new(0));
    let available = Arc::new(AtomicBool::new(true));
    let custom = Arc::new(CountingAdapter::new(
        "custom",
        "custom.echo",
        probes.clone(),
        available.clone(),
    ));

    let client = PaperForgeClient::with_config(
        ClientConfig::new()
            .with_enabled_tools::<[&str; 0], &str>([])
            .with_adapter(custom)
            .with_env("PF_TEST_A", "1"),
    );
    assert_eq!(client.registered_tools(), vec!["custom".to_string()]);
    assert_eq!(probes.load(Ordering::SeqCst), 0);

    let mut events = Vec::new();
    let mut cb = |event: &Event| events.push(event.clone());
    let temp = TempDir::new("custom-echo");
    let res = client.run(
        &ToolRequest::new("custom.echo").input_string("message", "hello-sdk"),
        RunOptions::new()
            .on_event(&mut cb)
            .env("PF_TEST_B", "2")
            .cwd(&temp.0),
    );
    drop(cb);
    assert_eq!(res.status, STATUS_SUCCEEDED, "{:?}", res.error);
    assert_eq!(res.tool, "custom");
    assert_eq!(res.tool_version, "1.2.3-custom");
    assert_eq!(res.metadata["echo"], "hello-sdk");
    assert_eq!(res.metadata["env_count"], 2);
    assert_eq!(
        res.metadata["cwd"].as_str(),
        Some(temp.0.to_string_lossy().as_ref())
    );
    assert_eq!(probes.load(Ordering::SeqCst), 1);
    assert!(events
        .iter()
        .any(|e| e.stage == "echo" && e.state == "done"));
    assert!(events.iter().any(|e| e.stage == "run" && e.state == "done"));

    // Unsupported verb on custom tool
    let bad_verb = client.run(&ToolRequest::new("custom.nope"), RunOptions::default());
    assert_eq!(bad_verb.status, STATUS_FAILED);
    assert_eq!(bad_verb.error.as_ref().unwrap().code, "unsupported");

    // Dynamic registration via register_adapter
    let probes2 = Arc::new(AtomicUsize::new(0));
    let avail2 = Arc::new(AtomicBool::new(true));
    client.register_adapter(Arc::new(CountingAdapter::new(
        "plugin-x",
        "plugin-x.ping",
        probes2.clone(),
        avail2,
    )));
    assert_eq!(
        client.registered_tools(),
        vec!["custom".to_string(), "plugin-x".to_string()]
    );
    let ping = client.run(&ToolRequest::new("plugin-x.ping"), RunOptions::default());
    assert_eq!(ping.status, STATUS_SUCCEEDED);
    assert_eq!(probes2.load(Ordering::SeqCst), 1);
}

#[test]
fn enabled_tools_hides_disabled_builtins_and_refuses_them_as_unsupported() {
    let Some(ocr_cmd) = fake_command("ocr") else {
        eprintln!("python not available; skipping enabled_tools test");
        return;
    };
    let client = PaperForgeClient::with_config(
        ClientConfig::new()
            .with_ocr_command(ocr_cmd)
            .with_trans_command(fake_command("trans").unwrap())
            .with_fetch_command(fake_command("fetch").unwrap())
            .with_embed_command(fake_command("embed").unwrap())
            .with_enabled_tools(["ocr"]),
    );

    assert_eq!(client.registered_tools(), vec!["ocr".to_string()]);
    assert!(client.capability("ocr").is_some());
    assert!(client.capability("trans").is_none());
    assert!(client.capability("fetch").is_none());
    assert!(client.capability("embed").is_none());

    let caps = client.capabilities();
    assert_eq!(caps.len(), 1);
    assert!(caps.contains_key("ocr"));

    let trans_res = client.run(&ToolRequest::new("trans.doctor"), RunOptions::default());
    assert_eq!(trans_res.status, STATUS_FAILED);
    assert_eq!(trans_res.error.as_ref().unwrap().code, "unsupported");

    let fetch_res = client.run(&ToolRequest::new("fetch.doctor"), RunOptions::default());
    assert_eq!(fetch_res.status, STATUS_FAILED);
    assert_eq!(fetch_res.error.as_ref().unwrap().code, "unsupported");

    let embed_res = client.run(&ToolRequest::new("embed.doctor"), RunOptions::default());
    assert_eq!(embed_res.status, STATUS_FAILED);
    assert_eq!(embed_res.error.as_ref().unwrap().code, "unsupported");

    let ocr_res = client.run(&ToolRequest::new("ocr.doctor"), RunOptions::default());
    assert_eq!(ocr_res.status, STATUS_SUCCEEDED, "{:?}", ocr_res.error);
}

#[test]
fn lazy_probing_invalidation_and_set_tool_command() {
    let ocr_probes = Arc::new(AtomicUsize::new(0));
    let trans_probes = Arc::new(AtomicUsize::new(0));
    let fetch_probes = Arc::new(AtomicUsize::new(0));

    let client = PaperForgeClient::with_config(
        ClientConfig::new()
            .with_enabled_tools(["ocr", "trans", "fetch"])
            .with_adapter(Arc::new(CountingAdapter::new(
                "ocr",
                "ocr.ping",
                ocr_probes.clone(),
                Arc::new(AtomicBool::new(true)),
            )))
            .with_adapter(Arc::new(CountingAdapter::new(
                "trans",
                "trans.ping",
                trans_probes.clone(),
                Arc::new(AtomicBool::new(true)),
            )))
            .with_adapter(Arc::new(CountingAdapter::new(
                "fetch",
                "fetch.ping",
                fetch_probes.clone(),
                Arc::new(AtomicBool::new(true)),
            ))),
    );

    // No eager probing on construction
    assert_eq!(ocr_probes.load(Ordering::SeqCst), 0);
    assert_eq!(trans_probes.load(Ordering::SeqCst), 0);
    assert_eq!(fetch_probes.load(Ordering::SeqCst), 0);

    // Probing & running ocr must NOT probe trans or fetch
    assert!(client.capability("ocr").unwrap().available);
    assert_eq!(ocr_probes.load(Ordering::SeqCst), 1);
    assert_eq!(trans_probes.load(Ordering::SeqCst), 0);
    assert_eq!(fetch_probes.load(Ordering::SeqCst), 0);

    let run_res = client.run(&ToolRequest::new("ocr.ping"), RunOptions::default());
    assert_eq!(run_res.status, STATUS_SUCCEEDED);
    assert_eq!(ocr_probes.load(Ordering::SeqCst), 1);
    assert_eq!(trans_probes.load(Ordering::SeqCst), 0);
    assert_eq!(fetch_probes.load(Ordering::SeqCst), 0);

    // invalidate_capability re-probes only that tool
    client.invalidate_capability("ocr");
    assert!(client.capability("ocr").unwrap().available);
    assert_eq!(ocr_probes.load(Ordering::SeqCst), 2);
    assert_eq!(trans_probes.load(Ordering::SeqCst), 0);
    assert_eq!(fetch_probes.load(Ordering::SeqCst), 0);

    // capabilities() resolves remaining uncached tools without re-probing cached ocr
    let all_caps = client.capabilities();
    assert_eq!(all_caps.len(), 3);
    assert_eq!(ocr_probes.load(Ordering::SeqCst), 2);
    assert_eq!(trans_probes.load(Ordering::SeqCst), 1);
    assert_eq!(fetch_probes.load(Ordering::SeqCst), 1);

    // invalidate_all_capabilities clears every cached entry
    client.invalidate_all_capabilities();
    assert!(client.capability("fetch").unwrap().available);
    assert_eq!(fetch_probes.load(Ordering::SeqCst), 2);
    assert_eq!(ocr_probes.load(Ordering::SeqCst), 2);
    assert_eq!(trans_probes.load(Ordering::SeqCst), 1);

    // set_tool_command swaps built-in adapter & invalidates its cache
    let Some(ocr_cmd) = fake_command("ocr") else {
        return;
    };
    let refresh_client = PaperForgeClient::with_config(
        ClientConfig::new().with_ocr_binary("definitely-not-a-real-paperforge-binary"),
    );
    assert!(!refresh_client.capability("ocr").unwrap().available);
    refresh_client.set_tool_command("ocr", ocr_cmd).unwrap();
    let refreshed = refresh_client.capability("ocr").unwrap();
    assert!(refreshed.available);
    assert_eq!(refreshed.tool_version, "0.1.0-fake");
    let doc = refresh_client.run(&ToolRequest::new("ocr.doctor"), RunOptions::default());
    assert_eq!(doc.status, STATUS_SUCCEEDED);

    // set_tool_command rejects non-builtin tool names
    let err = refresh_client.set_tool_command("custom", ToolCommand::new("echo"));
    assert!(matches!(err, Err(SdkError::InvalidInput(_))));
}

#[test]
fn artifact_hash_mode_skip_vs_always_across_adapters() {
    let Some(client) = fake_client() else {
        eprintln!("python not available; skipping artifact hash mode test");
        return;
    };
    let temp = TempDir::new("hash-mode");

    // 1. OCR parse
    let source = temp.0.join("payload.json");
    write_dummy(&source, b"{}");
    let ocr_always = client.run(
        &ToolRequest::ocr_parse(&source, temp.0.join("bundle_always"))
            .option("provider", "preparsed"),
        RunOptions::new().hash_mode(ArtifactHashMode::Always),
    );
    assert_eq!(ocr_always.status, STATUS_SUCCEEDED);
    assert_eq!(
        ocr_always
            .artifact("ocr_ir")
            .unwrap()
            .sha256
            .as_deref()
            .map(str::len),
        Some(64)
    );

    let ocr_skip = client.run(
        &ToolRequest::ocr_parse(&source, temp.0.join("bundle_skip"))
            .option("provider", "preparsed"),
        RunOptions::new().hash_mode(ArtifactHashMode::Skip),
    );
    assert_eq!(ocr_skip.status, STATUS_SUCCEEDED);
    assert_eq!(ocr_skip.artifact("ocr_ir").unwrap().sha256, None);
    assert_eq!(ocr_skip.artifact("ocr_raw").unwrap().sha256, None);
    assert_eq!(ocr_skip.artifact("markdown").unwrap().sha256, None);
    assert_eq!(ocr_skip.artifact("ocr_manifest").unwrap().sha256, None);
    assert!(ocr_skip.artifact("ocr_ir").unwrap().bytes.is_some());

    // 2. Trans translate
    let pdf = temp.0.join("paper.pdf");
    write_dummy(&pdf, b"%PDF-1.4 fake");
    let trans_always = client.run(
        &ToolRequest::trans_translate(&pdf, temp.0.join("trans_always")).option("provider", "mock"),
        RunOptions::new().hash_mode(ArtifactHashMode::Always),
    );
    assert_eq!(trans_always.status, STATUS_SUCCEEDED);
    assert!(trans_always
        .artifact("translated_pdf")
        .unwrap()
        .sha256
        .is_some());

    let trans_skip = client.run(
        &ToolRequest::trans_translate(&pdf, temp.0.join("trans_skip")).option("provider", "mock"),
        RunOptions::new().hash_mode(ArtifactHashMode::Skip),
    );
    assert_eq!(trans_skip.status, STATUS_SUCCEEDED);
    assert_eq!(trans_skip.artifact("translated_pdf").unwrap().sha256, None);
    assert_eq!(trans_skip.artifact("layout_json").unwrap().sha256, None);
    assert_eq!(
        trans_skip.artifact("translation_json").unwrap().sha256,
        None
    );

    // 3. Fetch search & export_citations
    let search_always = client.run(
        &ToolRequest::fetch_search("hash test").output_dir(temp.0.join("search_always")),
        RunOptions::new().hash_mode(ArtifactHashMode::Always),
    );
    assert_eq!(search_always.status, STATUS_SUCCEEDED);
    assert_eq!(
        search_always
            .artifact("search_results_json")
            .unwrap()
            .sha256
            .as_deref()
            .map(str::len),
        Some(64)
    );

    let search_skip = client.run(
        &ToolRequest::fetch_search("hash test").output_dir(temp.0.join("search_skip")),
        RunOptions::new().hash_mode(ArtifactHashMode::Skip),
    );
    assert_eq!(search_skip.status, STATUS_SUCCEEDED);
    assert_eq!(
        search_skip.artifact("search_results_json").unwrap().sha256,
        None
    );

    let cit_skip = client.run(
        &ToolRequest::new("fetch.export_citations")
            .input_value("identifiers", vec!["10.1000/ok"])
            .option("format", "bib")
            .output_dir(temp.0.join("cit_skip")),
        RunOptions::new().hash_mode(ArtifactHashMode::Skip),
    );
    assert_eq!(cit_skip.status, STATUS_SUCCEEDED);
    assert_eq!(cit_skip.artifact("citations").unwrap().sha256, None);
}

#[test]
fn env_and_cwd_forwarding_and_precedence_across_layers() {
    let Some(base_ocr) = fake_command("ocr") else {
        eprintln!("python not available; skipping env/cwd forwarding test");
        return;
    };
    let temp = TempDir::new("env-cwd");
    let cmd_dir = temp.0.join("cmd_dir");
    let run_dir = temp.0.join("run_dir");
    fs::create_dir_all(&cmd_dir).unwrap();
    fs::create_dir_all(&run_dir).unwrap();

    let ocr_cmd = base_ocr
        .with_env("PF_TEST_LAYER", "from-cmd")
        .with_env("PF_TEST_CMD_ONLY", "yes")
        .with_current_dir(&cmd_dir);
    let trans_cmd = fake_command("trans")
        .unwrap()
        .with_env("PF_TEST_LAYER", "from-cmd")
        .with_current_dir(&cmd_dir);
    let fetch_cmd = fake_command("fetch")
        .unwrap()
        .with_env("PF_TEST_LAYER", "from-cmd")
        .with_current_dir(&cmd_dir);

    let client = PaperForgeClient::with_config(
        ClientConfig::new()
            .with_ocr_command(ocr_cmd)
            .with_trans_command(trans_cmd)
            .with_fetch_command(fetch_cmd)
            .with_env("PF_TEST_LAYER", "from-config")
            .with_env("PF_TEST_CFG_ONLY", "yes")
            .with_env("PAPERFORGE_TRANS_API_KEY", "config-key"),
    );

    let canon = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());

    // 1. Default run inherits ToolCommand.current_dir and ClientConfig overrides ToolCommand.envs
    let ocr_default = client.run(&ToolRequest::new("ocr.doctor"), RunOptions::default());
    assert_eq!(ocr_default.status, STATUS_SUCCEEDED);
    assert_eq!(ocr_default.metadata["env"]["PF_TEST_CMD_ONLY"], "yes");
    assert_eq!(ocr_default.metadata["env"]["PF_TEST_CFG_ONLY"], "yes");
    assert_eq!(ocr_default.metadata["env"]["PF_TEST_LAYER"], "from-config");
    assert_eq!(
        canon(Path::new(ocr_default.metadata["cwd"].as_str().unwrap())),
        canon(&cmd_dir)
    );

    // 2. RunOptions env + cwd override ClientConfig and ToolCommand (tested on fetch.doctor)
    let fetch_overridden = client.run(
        &ToolRequest::new("fetch.doctor"),
        RunOptions::new()
            .env("PF_TEST_LAYER", "from-run")
            .envs([("PF_TEST_RUN_ONLY", "yes")])
            .cwd(&run_dir),
    );
    assert_eq!(fetch_overridden.status, STATUS_SUCCEEDED);
    assert_eq!(
        fetch_overridden.metadata["env"]["PF_TEST_LAYER"],
        "from-run"
    );
    assert_eq!(fetch_overridden.metadata["env"]["PF_TEST_RUN_ONLY"], "yes");
    assert_eq!(fetch_overridden.metadata["env"]["PF_TEST_CFG_ONLY"], "yes");
    assert_eq!(
        canon(Path::new(
            fetch_overridden.metadata["cwd"].as_str().unwrap()
        )),
        canon(&run_dir)
    );

    // 3. Adapter-specific env (trans api_key option) overrides RunOptions and ClientConfig
    let pdf = temp.0.join("paper.pdf");
    write_dummy(&pdf, b"%PDF-1.4 fake");
    let out_run_key = temp.0.join("out_run_key");
    let res_run_key = client.run(
        &ToolRequest::trans_translate(&pdf, &out_run_key).option("provider", "mock"),
        RunOptions::new()
            .env("PAPERFORGE_TRANS_API_KEY", "run-key")
            .env("PF_TEST_LAYER", "from-run")
            .cwd(&run_dir),
    );
    assert_eq!(
        res_run_key.status, STATUS_SUCCEEDED,
        "{:?}",
        res_run_key.error
    );
    assert_eq!(
        fs::read_to_string(out_run_key.join("env_api_key.txt")).unwrap(),
        "run-key"
    );
    let inv: Value = serde_json::from_str(
        &fs::read_to_string(out_run_key.join("trans_invocation.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(inv["env"]["PF_TEST_LAYER"], "from-run");
    assert_eq!(
        canon(Path::new(inv["cwd"].as_str().unwrap())),
        canon(&run_dir)
    );

    let out_opt_key = temp.0.join("out_opt_key");
    let res_opt_key = client.run(
        &ToolRequest::trans_translate(&pdf, &out_opt_key)
            .option("provider", "mock")
            .option("api_key", "option-key"),
        RunOptions::new().env("PAPERFORGE_TRANS_API_KEY", "run-key"),
    );
    assert_eq!(
        res_opt_key.status, STATUS_SUCCEEDED,
        "{:?}",
        res_opt_key.error
    );
    assert_eq!(
        fs::read_to_string(out_opt_key.join("env_api_key.txt")).unwrap(),
        "option-key"
    );
}

#[test]
fn embed_operations_env_key_progress_and_cancel() {
    let Some(embed_cmd) = fake_command("embed") else {
        eprintln!("python not available; skipping embed adapter test");
        return;
    };
    let temp = TempDir::new("embed");
    let units = temp.0.join("units.jsonl");
    let db = temp.0.join("index.sqlite");
    write_dummy(
        &units,
        b"{\"doc_id\":\"d1\",\"unit_id\":\"u1\",\"text\":\"hello\"}\n",
    );

    let client = PaperForgeClient::with_config(
        ClientConfig::new()
            .with_embed_command(embed_cmd)
            .with_env("PF_TEST_LAYER", "from-client"),
    );
    let cap = client.capability("embed").expect("embed capability");
    assert!(cap.available);
    assert_eq!(cap.tool_version, "0.1.0-fake");
    for op in [
        "embed.index",
        "embed.search",
        "embed.relations",
        "embed.models",
        "embed.doctor",
    ] {
        assert!(cap.operations.contains(&op.to_string()), "missing {op}");
    }

    // 1. embed.doctor + env/cwd forwarding
    let doctor = client.run(
        &ToolRequest::new("embed.doctor")
            .option("model_dir", temp.0.to_string_lossy().into_owned()),
        RunOptions::new().env("PF_TEST_RUN", "ok").cwd(&temp.0),
    );
    assert_eq!(doctor.status, STATUS_SUCCEEDED, "{:?}", doctor.error);
    assert_eq!(doctor.metadata["fts5_available"], true);
    assert_eq!(doctor.metadata["env"]["PF_TEST_LAYER"], "from-client");
    assert_eq!(doctor.metadata["env"]["PF_TEST_RUN"], "ok");

    // 2. embed.models
    let models = client.run(
        &ToolRequest::new("embed.models").option("no_hash", true),
        RunOptions::default(),
    );
    assert_eq!(models.status, STATUS_SUCCEEDED, "{:?}", models.error);
    assert_eq!(models.metadata["no_hash"], true);
    assert_eq!(models.metadata["models"].as_array().unwrap().len(), 1);

    // 3. embed.index streams stderr progress, injects api_key via env only, respects hash_mode
    let mut events = Vec::new();
    let mut on_event = |event: &Event| events.push(event.clone());
    let indexed = client.run(
        &ToolRequest::embed_index(&units, &db)
            .option("provider", "openai")
            .option("model", "text-embedding-3-small")
            .option("api_key", "sk-embed-super-secret-12345")
            .option("batch_size", 64),
        RunOptions::new()
            .on_event(&mut on_event)
            .hash_mode(ArtifactHashMode::Always),
    );
    assert_eq!(indexed.status, STATUS_SUCCEEDED, "{:?}", indexed.error);
    let db_artifact = indexed.artifact("embed_index_db").expect("embed_index_db");
    assert_eq!(db_artifact.media_type, "application/x-sqlite3");
    assert!(db_artifact.sha256.is_some());
    assert!(events.iter().any(|e| e.stage == "index"
        && e.state == "progress"
        && e.payload["event"] == "index_progress"));

    let inv: Value =
        serde_json::from_str(&fs::read_to_string(temp.0.join("embed_invocation.json")).unwrap())
            .unwrap();
    assert_eq!(inv["api_key_env"], "sk-embed-super-secret-12345");
    assert!(
        !inv["argv"]
            .as_array()
            .unwrap()
            .iter()
            .any(|arg| arg.as_str().unwrap_or("").contains("sk-embed-super-secret")),
        "api_key must never appear in argv"
    );

    let skipped_hash = client.run(
        &ToolRequest::embed_index(&units, &db).option("provider", "hash"),
        RunOptions::new().hash_mode(ArtifactHashMode::Skip),
    );
    assert_eq!(skipped_hash.status, STATUS_SUCCEEDED);
    assert!(skipped_hash
        .artifact("embed_index_db")
        .unwrap()
        .sha256
        .is_none());

    // 4. embed.search + api_key env injection
    let search = client.run(
        &ToolRequest::embed_search("survival analysis", &db)
            .option("mode", "hybrid")
            .option("rewrite", true)
            .option("rerank", true)
            .option("limit", 5)
            .option("api_key", "sk-search-secret-9999"),
        RunOptions::default(),
    );
    assert_eq!(search.status, STATUS_SUCCEEDED, "{:?}", search.error);
    assert_eq!(search.metadata["mode"], "hybrid");
    assert_eq!(search.metadata["rewrite"], true);
    assert_eq!(search.metadata["rerank"], true);
    assert_eq!(search.metadata["has_api_key_env"], true);
    assert_eq!(search.metadata["api_key_in_argv"], false);
    assert_eq!(search.metadata["hits"].as_array().unwrap().len(), 1);

    // 5. embed.relations
    let relations = client.run(
        &ToolRequest::embed_relations("d1", &db).option("limit", 3),
        RunOptions::default(),
    );
    assert_eq!(relations.status, STATUS_SUCCEEDED, "{:?}", relations.error);
    assert_eq!(relations.metadata["doc_id"], "d1");
    assert_eq!(relations.metadata["limit"], "3");

    // 6. Unknown option rejected
    let bad = client.run(
        &ToolRequest::embed_search("q", &db).option("bogus_flag", true),
        RunOptions::default(),
    );
    assert_eq!(bad.status, STATUS_FAILED);
    assert_eq!(bad.error.as_ref().unwrap().code, "invalid_input");

    // 7. Secret redaction on failed JSON envelope
    let fail_units = temp.0.join("fail_secret.jsonl");
    write_dummy(&fail_units, b"{}\n");
    let failed = client.run(
        &ToolRequest::embed_index(&fail_units, &db),
        RunOptions::default(),
    );
    assert_eq!(failed.status, STATUS_FAILED);
    let err = failed.error.as_ref().unwrap();
    assert_eq!(err.code, "auth_missing");
    assert!(!err.message.contains("secret_embed_token_9999"));
    assert!(err.message.contains("Bearer [REDACTED]"));

    // 8. Graceful cancel via --cancel-stdin (exit 130 -> STATUS_CANCELLED)
    let cancel_units = temp.0.join("wait_cancel.jsonl");
    write_dummy(&cancel_units, b"{}\n");
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(80));
        flag.store(true, Ordering::Relaxed);
    });
    let cancelled = client.run(
        &ToolRequest::embed_index(&cancel_units, &db),
        RunOptions::new()
            .cancel(cancel)
            .timeout(Duration::from_secs(10)),
    );
    handle.join().unwrap();
    assert_eq!(cancelled.status, STATUS_CANCELLED, "{cancelled:?}");
    assert_eq!(cancelled.error.as_ref().unwrap().code, "cancelled");

    // 9. set_tool_command("embed", ...) swaps to embed-legacy (no --cancel-stdin flag)
    let Some(legacy_cmd) = fake_command("embed-legacy") else {
        return;
    };
    client.set_tool_command("embed", legacy_cmd).unwrap();
    let legacy_res = client.run(
        &ToolRequest::embed_index(&units, &db),
        RunOptions::default(),
    );
    assert_eq!(
        legacy_res.status, STATUS_SUCCEEDED,
        "{:?}",
        legacy_res.error
    );
    let legacy_inv: Value =
        serde_json::from_str(&fs::read_to_string(temp.0.join("embed_invocation.json")).unwrap())
            .unwrap();
    assert!(
        !legacy_inv["argv"]
            .as_array()
            .unwrap()
            .iter()
            .any(|arg| arg.as_str() == Some("--cancel-stdin")),
        "legacy embed should not receive --cancel-stdin"
    );
}
