use paperforge_sdk::{
    Artifact, ErrorInfo, Event, RunResult, ToolRequest, PROTOCOL_VERSION, SDK_VERSION,
    STATUS_FAILED, STATUS_SUCCEEDED,
};
use serde_json::json;
use std::path::PathBuf;

#[test]
fn versions_are_independent() {
    assert_eq!(SDK_VERSION, "0.2.0");
    assert_eq!(PROTOCOL_VERSION, "0.1.0");
}

#[test]
fn tool_request_builder_and_serialization() {
    let request = ToolRequest::trans_translate("paper.pdf", "out")
        .option("source_lang", "en")
        .option("target_lang", "zh")
        .metadata("trace", "abc")
        .job_id("job-1");
    assert_eq!(request.operation, "trans.translate");
    assert_eq!(request.tool(), "trans");
    assert_eq!(request.input["path"], json!("paper.pdf"));
    assert_eq!(request.output_dir, Some(PathBuf::from("out")));
    assert_eq!(request.options["source_lang"], json!("en"));
    let encoded = serde_json::to_value(&request).unwrap();
    assert_eq!(encoded["operation"], "trans.translate");
    assert_eq!(encoded["options"]["target_lang"], json!("zh"));
    let decoded: ToolRequest = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, request);
}

#[test]
fn run_result_roundtrip_and_raise_for_status() {
    let result = RunResult {
        tool: "ocr".to_string(),
        tool_version: "0.1.5".to_string(),
        job_id: "job-1".to_string(),
        status: STATUS_SUCCEEDED.to_string(),
        artifacts: vec![Artifact::new(
            "document_bundle",
            "bundle",
            "inode/directory",
        )],
        ..RunResult::default()
    };
    assert!(result.is_ok());
    assert!(result.artifact("document_bundle").is_some());
    assert!(result.artifact("missing").is_none());
    let encoded = serde_json::to_value(&result).unwrap();
    assert_eq!(encoded["protocol_version"], json!("0.1.0"));
    assert_eq!(encoded["tool_version"], json!("0.1.5"));
    let decoded: RunResult = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, result);
    assert!(result.raise_for_status().is_ok());

    let failed = RunResult {
        tool: "trans".to_string(),
        status: STATUS_FAILED.to_string(),
        error: Some(ErrorInfo::new("invalid_input", "bad option").with_stage("trans")),
        ..RunResult::default()
    };
    let error = failed.raise_for_status().unwrap_err();
    assert_eq!(error.result.error.unwrap().code, "invalid_input");
}

#[test]
fn bundled_schema_is_valid_json_with_definitions() {
    let schema: serde_json::Value = serde_json::from_str(include_str!(
        "../../../protocol/paperforge-protocol-0.1.0.schema.json"
    ))
    .unwrap();
    let defs = schema["$defs"].as_object().unwrap();
    for name in [
        "artifact",
        "error",
        "runResult",
        "toolRequest",
        "event",
        "toolCapability",
    ] {
        assert!(defs.contains_key(name), "missing schema definition: {name}");
    }
    assert_eq!(
        defs["runResult"]["properties"]["protocol_version"]["$ref"],
        "#/$defs/protocolVersion"
    );
    assert_eq!(
        defs["toolRequest"]["properties"]["operation"]["pattern"],
        "^[a-z][a-z0-9_-]*\\.[a-z][a-z0-9_]*$"
    );
}

#[test]
fn event_json_roundtrip() {
    let event = Event {
        protocol_version: PROTOCOL_VERSION.to_string(),
        tool: "trans".to_string(),
        job_id: "job-1".to_string(),
        seq: 3,
        timestamp: "2026-01-01T00:00:00.000Z".to_string(),
        stage: "translate".to_string(),
        state: "progress".to_string(),
        payload: serde_json::Map::from_iter([("done".to_string(), json!(2))]),
    };
    let line = event.to_json().unwrap();
    let decoded = Event::from_json(&line).unwrap();
    assert_eq!(decoded, event);
}
