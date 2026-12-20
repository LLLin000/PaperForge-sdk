//! PaperForge-ocr adapter. Invokes the existing `paperforge-ocr` CLI; no Python binding required.

use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::{
    probe_help_text, probe_tool, process_failure, write_secret_temp_json_with_fallback, ToolAdapter,
};
use crate::artifacts::{artifact_for_dir, artifact_for_existing_with_mode};
use crate::context::RunContext;
use crate::error::SdkError;
use crate::models::{
    Artifact, ErrorInfo, RunResult, ToolCapability, ToolRequest, EVENT_STATE_DONE,
    EVENT_STATE_FAILED, EVENT_STATE_PROGRESS, EVENT_STATE_STARTED, STATUS_FAILED, STATUS_SUCCEEDED,
};
use crate::options::{input_path, opt_bool, opt_object, opt_string, reject_unknown};
use crate::process::{run_capture_in_dir, run_process_in_dir, ProcessOutput, ToolCommand};

const OCR_OPERATIONS: &[&str] = &["ocr.parse", "ocr.derive", "ocr.providers", "ocr.doctor"];
const OCR_PARSE_OPTIONS: &[&str] = &[
    "provider",
    "provider_config",
    "doc_id",
    "pdf_path",
    "arbiter_mode",
    "uncaged_seam1",
    "pdf_backend",
    "materialize_assets",
    "export_markdown",
];
const OCR_DERIVE_OPTIONS: &[&str] = &[
    "pdf_path",
    "arbiter_mode",
    "uncaged_seam1",
    "pdf_backend",
    "materialize_assets",
    "export_markdown",
];

pub(crate) struct OcrAdapter {
    command: ToolCommand,
    parse_flags: OnceLock<(bool, bool)>,
}

impl OcrAdapter {
    pub(crate) fn new(command: ToolCommand) -> Self {
        Self {
            command,
            parse_flags: OnceLock::new(),
        }
    }

    fn parse_flags(&self) -> (bool, bool) {
        *self.parse_flags.get_or_init(|| {
            let help = probe_help_text(&self.command, "parse");
            (
                help.contains("--cancel-stdin"),
                help.contains("--provider-config-file"),
            )
        })
    }

    fn run_parse(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, OCR_PARSE_OPTIONS, "ocr.parse")?;
        let source = input_path(&request.input, &["path", "source"])?
            .ok_or_else(|| SdkError::invalid("ocr.parse requires input.path or input.source"))?;
        if !source.is_file() {
            return Err(SdkError::not_found(format!(
                "source file not found: {}",
                source.display()
            )));
        }
        let bundle_dir = request
            .output_dir
            .clone()
            .unwrap_or_else(|| default_bundle_dir(&source));

        let is_pdf = source
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"));
        let provider = opt_string(&request.options, "provider")?.unwrap_or_else(|| {
            if is_pdf {
                "paddleocr".to_string()
            } else {
                "preparsed".to_string()
            }
        });
        let doc_id = opt_string(&request.options, "doc_id")?;
        let pdf_path = match opt_string(&request.options, "pdf_path")? {
            Some(path) => {
                let path = PathBuf::from(path);
                if !path.is_file() {
                    return Err(SdkError::not_found(format!(
                        "pdf_path not found: {}",
                        path.display()
                    )));
                }
                Some(path)
            }
            None if is_pdf => Some(source.clone()),
            None => None,
        };

        ctx.check_cancelled()?;
        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("ocr.parse".to_string()),
        );
        started.insert("provider".to_string(), Value::String(provider.clone()));
        started.insert(
            "source".to_string(),
            Value::String(source.to_string_lossy().into_owned()),
        );
        started.insert(
            "bundle_dir".to_string(),
            Value::String(bundle_dir.to_string_lossy().into_owned()),
        );
        ctx.emit("ocr", EVENT_STATE_STARTED, started);

        let (supports_cancel_stdin, supports_provider_config_file) = self.parse_flags();
        let mut command = self.command.command();
        command
            .arg("parse")
            .arg(&source)
            .arg("--bundle")
            .arg(&bundle_dir)
            .arg("--provider")
            .arg(&provider)
            .arg("--json")
            .arg("--progress");
        if supports_cancel_stdin {
            command.arg("--cancel-stdin");
        }
        if let Some(doc_id) = doc_id.as_deref() {
            command.arg("--doc-id").arg(doc_id);
        }
        if let Some(pdf_path) = pdf_path.as_deref() {
            command.arg("--pdf").arg(pdf_path);
        }
        let mut _provider_config_guard = None;
        if let Some(provider_config) = opt_object(&request.options, "provider_config")? {
            if !provider_config.is_empty() {
                if supports_provider_config_file {
                    let (path, guard) = write_secret_temp_json_with_fallback(
                        "ocr-provider-config",
                        &ctx.job_id,
                        provider_config,
                        Some(&bundle_dir),
                    )?;
                    command.arg("--provider-config-file").arg(&path);
                    _provider_config_guard = Some(guard);
                } else {
                    command
                        .arg("--provider-config")
                        .arg(Value::Object(provider_config.clone()).to_string());
                }
            }
        }
        push_engine_args(&mut command, &request.options)?;

        let mut summary_lines: Vec<String> = Vec::new();
        let cancel = ctx.cancel.clone();
        let timeout = ctx.timeout;
        let envs = ctx.envs.clone();
        let cwd = ctx.cwd.clone();
        let output = {
            let emitter = &mut ctx.emitter;
            let mut on_line = |line: &str| {
                if let Ok(value) = serde_json::from_str::<Value>(line) {
                    if let Some(object) = value.as_object() {
                        if let Some(event_name) = object.get("event").and_then(Value::as_str) {
                            let mut payload = object.clone();
                            payload.insert(
                                "legacy_event".to_string(),
                                Value::String(event_name.to_string()),
                            );
                            emitter.emit("ocr", EVENT_STATE_PROGRESS, payload);
                            return;
                        }
                    }
                }
                summary_lines.push(line.to_string());
            };
            run_process_in_dir(
                &mut command,
                cancel,
                timeout,
                supports_cancel_stdin,
                &envs,
                cwd.as_deref(),
                &mut on_line,
            )?
        };

        handle_process_status("ocr.parse", output, &summary_lines)?;
        let summary = parse_summary("ocr.parse", &summary_lines, "")?;
        finish_ocr_summary(ctx, summary, &bundle_dir, "ocr")
    }

    fn run_derive(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, OCR_DERIVE_OPTIONS, "ocr.derive")?;
        let bundle_dir = input_path(&request.input, &["bundle", "path"])?
            .ok_or_else(|| SdkError::invalid("ocr.derive requires input.bundle or input.path"))?;
        if !bundle_dir.is_dir() {
            return Err(SdkError::not_found(format!(
                "OCR bundle directory not found: {}",
                bundle_dir.display()
            )));
        }
        let pdf_path = opt_string(&request.options, "pdf_path")?.map(PathBuf::from);
        if let Some(path) = pdf_path.as_deref() {
            if !path.is_file() {
                return Err(SdkError::not_found(format!(
                    "pdf_path not found: {}",
                    path.display()
                )));
            }
        }

        ctx.check_cancelled()?;
        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("ocr.derive".to_string()),
        );
        started.insert(
            "bundle_dir".to_string(),
            Value::String(bundle_dir.to_string_lossy().into_owned()),
        );
        ctx.emit("derive", EVENT_STATE_STARTED, started);

        let mut command = self.command.command();
        command.arg("rebuild").arg(&bundle_dir).arg("--json");
        if let Some(pdf_path) = pdf_path.as_deref() {
            command.arg("--pdf").arg(pdf_path);
        }
        push_engine_args(&mut command, &request.options)?;

        let mut summary_lines: Vec<String> = Vec::new();
        let cancel = ctx.cancel.clone();
        let timeout = ctx.timeout;
        let envs = ctx.envs.clone();
        let cwd = ctx.cwd.clone();
        let output = {
            let emitter = &mut ctx.emitter;
            let mut on_line = |line: &str| {
                if let Ok(value) = serde_json::from_str::<Value>(line) {
                    if let Some(object) = value.as_object() {
                        if let Some(event_name) = object.get("event").and_then(Value::as_str) {
                            let mut payload = object.clone();
                            payload.insert(
                                "legacy_event".to_string(),
                                Value::String(event_name.to_string()),
                            );
                            emitter.emit("derive", EVENT_STATE_PROGRESS, payload);
                            return;
                        }
                    }
                }
                summary_lines.push(line.to_string());
            };
            run_process_in_dir(
                &mut command,
                cancel,
                timeout,
                false,
                &envs,
                cwd.as_deref(),
                &mut on_line,
            )?
        };

        handle_process_status("ocr.derive", output, &summary_lines)?;
        let summary = parse_summary("ocr.derive", &summary_lines, "")?;
        finish_ocr_summary(ctx, summary, &bundle_dir, "derive")
    }

    fn run_providers(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, &[], "ocr.providers")?;
        ctx.check_cancelled()?;
        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("ocr.providers".to_string()),
        );
        ctx.emit("providers", EVENT_STATE_STARTED, started);
        let mut command = self.command.command();
        command.arg("providers").arg("--json");
        let (output, stdout) = run_capture_in_dir(
            &mut command,
            ctx.cancel.clone(),
            ctx.timeout,
            &ctx.envs,
            ctx.cwd.as_deref(),
        )?;
        if output.cancelled || output.returncode == Some(130) {
            return Err(SdkError::Cancelled("ocr.providers cancelled".to_string()));
        }
        if output.timed_out {
            return Err(SdkError::Timeout("ocr.providers timed out".to_string()));
        }
        if output.returncode != Some(0) {
            return Err(process_failure("ocr.providers", output));
        }
        let report: Value = serde_json::from_str(stdout.trim()).map_err(|error| {
            SdkError::internal(format!("ocr.providers returned invalid JSON: {error}"))
        })?;
        let report_obj = report
            .as_object()
            .ok_or_else(|| SdkError::internal("ocr.providers response must be a JSON object"))?
            .clone();
        let mut done = Map::new();
        if let Some(providers) = report_obj.get("providers") {
            if !providers.is_array() {
                return Err(SdkError::internal(
                    "ocr.providers field `providers` must be a JSON array",
                ));
            }
            done.insert("providers".to_string(), providers.clone());
        }
        ctx.emit("providers", EVENT_STATE_DONE, done);
        Ok(ctx.finish_ok(Vec::new(), Map::new(), Vec::new(), report_obj))
    }

    fn run_doctor(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, &[], "ocr.doctor")?;
        ctx.check_cancelled()?;
        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("ocr.doctor".to_string()),
        );
        ctx.emit("doctor", EVENT_STATE_STARTED, started);
        let mut command = self.command.command();
        command.arg("doctor").arg("--json");
        let (output, stdout) = run_capture_in_dir(
            &mut command,
            ctx.cancel.clone(),
            ctx.timeout,
            &ctx.envs,
            ctx.cwd.as_deref(),
        )?;
        if output.cancelled || output.returncode == Some(130) {
            return Err(SdkError::Cancelled("ocr.doctor cancelled".to_string()));
        }
        if output.timed_out {
            return Err(SdkError::Timeout("ocr.doctor timed out".to_string()));
        }
        let parsed: Option<Value> = serde_json::from_str(stdout.trim()).ok();
        let Some(report) = parsed else {
            if output.returncode != Some(0) {
                return Err(process_failure("ocr.doctor", output));
            }
            return Err(SdkError::internal("ocr.doctor returned invalid JSON"));
        };
        let report_obj = report
            .as_object()
            .ok_or_else(|| SdkError::internal("ocr.doctor response must be a JSON object"))?
            .clone();
        let ok = report_obj
            .get("status")
            .and_then(Value::as_str)
            .map(|status| status == "ok")
            .unwrap_or(output.returncode == Some(0));
        let mut done = Map::new();
        done.insert("ok".to_string(), Value::Bool(ok));
        if let Some(version) = report_obj.get("version") {
            done.insert("version".to_string(), version.clone());
        }
        ctx.emit(
            "doctor",
            if ok {
                EVENT_STATE_DONE
            } else {
                EVENT_STATE_FAILED
            },
            done,
        );
        if ok {
            Ok(ctx.finish_ok(Vec::new(), Map::new(), Vec::new(), report_obj))
        } else {
            let error = ErrorInfo::new(
                "config_error",
                "paperforge-ocr doctor reported a degraded runtime",
            )
            .with_stage("doctor")
            .with_details(report_obj.clone());
            Ok(ctx.finish(
                STATUS_FAILED,
                Vec::new(),
                Map::new(),
                Vec::new(),
                Some(error),
                report_obj,
            ))
        }
    }
}

impl ToolAdapter for OcrAdapter {
    fn tool_name(&self) -> &str {
        "ocr"
    }

    fn capability(&self) -> ToolCapability {
        probe_tool("ocr", &self.command, OCR_OPERATIONS)
    }

    fn run(&self, request: &ToolRequest, ctx: &mut RunContext<'_>) -> Result<RunResult, SdkError> {
        match request.operation.as_str() {
            "ocr.parse" => self.run_parse(request, ctx),
            "ocr.derive" => self.run_derive(request, ctx),
            "ocr.providers" => self.run_providers(request, ctx),
            "ocr.doctor" => self.run_doctor(request, ctx),
            other => Err(SdkError::invalid(format!(
                "unsupported operation `{other}` for ocr (expected ocr.parse, ocr.derive, ocr.providers or ocr.doctor)"
            ))),
        }
    }
}

fn default_bundle_dir(source: &Path) -> PathBuf {
    let parent = source.parent().unwrap_or_else(|| Path::new("."));
    let stem = source
        .file_stem()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("document");
    parent.join(format!("{stem}.ocr_bundle"))
}

fn push_engine_args(
    command: &mut std::process::Command,
    options: &Map<String, Value>,
) -> Result<(), SdkError> {
    if let Some(mode) = opt_string(options, "arbiter_mode")? {
        if !matches!(mode.as_str(), "hybrid" | "geom_only" | "off") {
            return Err(SdkError::invalid(
                "option `arbiter_mode` must be one of: hybrid, geom_only, off",
            ));
        }
        command.arg("--arbiter").arg(mode);
    }
    if let Some(uncaged) = opt_bool(options, "uncaged_seam1")? {
        if !uncaged {
            command.arg("--caged-seam1");
        }
    }
    if let Some(backend) = opt_string(options, "pdf_backend")? {
        if !matches!(backend.as_str(), "pdfium" | "pymupdf") {
            return Err(SdkError::invalid(
                "option `pdf_backend` must be one of: pdfium, pymupdf",
            ));
        }
        command.arg("--pdf-backend").arg(backend);
    }
    if let Some(materialize) = opt_bool(options, "materialize_assets")? {
        if !materialize {
            command.arg("--no-materialize");
        }
    }
    if let Some(markdown) = opt_bool(options, "export_markdown")? {
        if !markdown {
            command.arg("--no-markdown");
        }
    }
    Ok(())
}

fn handle_process_status(
    operation: &str,
    output: ProcessOutput,
    summary_lines: &[String],
) -> Result<(), SdkError> {
    if output.cancelled || output.returncode == Some(130) {
        return Err(SdkError::Cancelled(format!("{operation} cancelled")));
    }
    if output.timed_out {
        return Err(SdkError::Timeout(format!("{operation} timed out")));
    }
    if output.returncode == Some(0) {
        return Ok(());
    }
    // paperforge-ocr exits 2 when derivation completed but consistency failed.
    if output.returncode == Some(2)
        && serde_json::from_str::<Value>(summary_lines.join("\n").trim())
            .is_ok_and(|value| value.is_object())
    {
        return Ok(());
    }
    Err(process_failure(operation, output))
}

fn parse_summary(
    operation: &str,
    summary_lines: &[String],
    stderr: &str,
) -> Result<Value, SdkError> {
    let text = summary_lines.join("\n");
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(SdkError::internal(format!(
            "{operation} produced no JSON summary{}",
            if stderr.trim().is_empty() {
                String::new()
            } else {
                format!(" (stderr: {})", stderr.trim())
            }
        )));
    }
    serde_json::from_str(trimmed).map_err(|error| {
        SdkError::internal(format!("{operation} JSON summary parse failed: {error}"))
    })
}

fn finish_ocr_summary(
    ctx: &mut RunContext<'_>,
    summary: Value,
    bundle_dir: &Path,
    done_stage: &str,
) -> Result<RunResult, SdkError> {
    let summary_obj = summary
        .as_object()
        .ok_or_else(|| SdkError::internal("OCR summary must be a JSON object"))?
        .clone();
    let mut metadata = summary_obj.clone();
    metadata.insert(
        "bundle_dir".to_string(),
        Value::String(bundle_dir.to_string_lossy().into_owned()),
    );

    let consistency_passed = summary_obj
        .get("consistency_passed")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut warnings = super::value_string_list(summary_obj.get("degradations"));
    if !consistency_passed {
        for item in super::value_string_list(summary_obj.get("consistency_errors")) {
            warnings.push(item);
        }
    }

    let mut artifacts: Vec<Artifact> = Vec::new();
    if bundle_dir.is_dir() {
        let mut bundle_meta = Map::new();
        for key in [
            "doc_id",
            "result_hash",
            "raw_hash",
            "page_count",
            "block_count",
            "figure_count",
            "table_count",
            "consistency_passed",
        ] {
            if let Some(value) = summary_obj.get(key) {
                bundle_meta.insert(key.to_string(), value.clone());
            }
        }
        artifacts.push(artifact_for_dir(
            "document_bundle",
            bundle_dir,
            bundle_meta,
        )?);
        if let Some(artifact) = artifact_for_existing_with_mode(
            "ocr_ir",
            &bundle_dir.join("derived").join("resolved_document.json"),
            "application/json",
            ctx.hash_mode,
        )? {
            artifacts.push(artifact);
        }
        if let Some(artifact) = artifact_for_existing_with_mode(
            "ocr_raw",
            &bundle_dir.join("raw").join("raw_document.json"),
            "application/json",
            ctx.hash_mode,
        )? {
            artifacts.push(artifact);
        }
        if let Some(artifact) = artifact_for_existing_with_mode(
            "markdown",
            &bundle_dir.join("exports").join("fulltext.md"),
            "text/markdown",
            ctx.hash_mode,
        )? {
            artifacts.push(artifact);
        }
        if let Some(artifact) = artifact_for_existing_with_mode(
            "ocr_manifest",
            &bundle_dir.join("bundle.manifest.json"),
            "application/json",
            ctx.hash_mode,
        )? {
            artifacts.push(artifact);
        }
    }

    let (status, error) = if consistency_passed {
        (STATUS_SUCCEEDED.to_string(), None)
    } else {
        let mut details = Map::new();
        if let Some(consistency_errors) = summary_obj.get("consistency_errors") {
            details.insert("consistency_errors".to_string(), consistency_errors.clone());
        }
        let mut error = ErrorInfo::new(
            "verification_failed",
            "OCR consistency check failed; inspect consistency_errors in metadata",
        )
        .with_stage("ocr");
        if !details.is_empty() {
            error = error.with_details(details);
        }
        (STATUS_FAILED.to_string(), Some(error))
    };

    let mut done_payload = Map::new();
    for key in [
        "doc_id",
        "bundle_dir",
        "result_hash",
        "overall_health",
        "page_count",
        "block_count",
        "figure_count",
        "table_count",
        "consistency_passed",
    ] {
        if let Some(value) = summary_obj.get(key) {
            done_payload.insert(key.to_string(), value.clone());
        }
    }
    ctx.emit(
        done_stage,
        if consistency_passed {
            EVENT_STATE_DONE
        } else {
            crate::models::EVENT_STATE_FAILED
        },
        done_payload,
    );

    Ok(ctx.finish(&status, artifacts, Map::new(), warnings, error, metadata))
}
