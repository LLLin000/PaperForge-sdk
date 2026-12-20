//! PaperForge-trans adapter. Invokes the existing `paperforge-trans` CLI and consumes its JSONL events.

use serde_json::{Map, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;

use super::{
    probe_help_text, probe_tool, process_failure, value_string_list,
    write_secret_temp_json_with_fallback, ToolAdapter,
};
use crate::artifacts::{artifact_for_dir, artifact_for_existing_with_mode};
use crate::context::RunContext;
use crate::error::SdkError;
use crate::models::{
    Artifact, ErrorInfo, RunResult, ToolCapability, ToolRequest, EVENT_STATE_DONE,
    EVENT_STATE_FAILED, EVENT_STATE_PROGRESS, EVENT_STATE_STARTED, STATUS_FAILED, STATUS_PARTIAL,
    STATUS_SUCCEEDED,
};
use crate::options::{input_path, opt_bool, opt_object, opt_page_list, opt_string, reject_unknown};
use crate::process::{run_capture_in_dir, run_process_in_dir, ToolCommand};

const TRANS_OPERATIONS: &[&str] = &["trans.translate", "trans.doctor"];
const TRANS_DOCTOR_OPTIONS: &[&str] = &["config_path", "base_url", "model", "output"];
const TRANS_OPTIONS: &[&str] = &[
    "provider",
    "base_url",
    "model",
    "api_key",
    "config_path",
    "ocr_provider",
    "ocr_provider_config",
    "source_lang",
    "target_lang",
    "bundle_dir",
    "glossary",
    "font_path",
    "font",
    "layout_only",
    "preview",
    "preview_pages",
];

pub(crate) struct TransAdapter {
    command: ToolCommand,
    ocr_config_file_supported: OnceLock<bool>,
}

impl TransAdapter {
    pub(crate) fn new(command: ToolCommand) -> Self {
        Self {
            command,
            ocr_config_file_supported: OnceLock::new(),
        }
    }

    fn supports_ocr_config_file(&self) -> bool {
        *self.ocr_config_file_supported.get_or_init(|| {
            probe_help_text(&self.command, "translate").contains("--ocr-config-file")
        })
    }

    fn run_translate(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, TRANS_OPTIONS, "trans.translate")?;
        let pdf = input_path(&request.input, &["path", "pdf"])?
            .ok_or_else(|| SdkError::invalid("trans.translate requires input.path"))?;
        if !pdf.is_file() {
            return Err(SdkError::not_found(format!(
                "PDF file not found: {}",
                pdf.display()
            )));
        }
        let output_dir = request
            .output_dir
            .clone()
            .ok_or_else(|| SdkError::invalid("trans.translate requires output_dir"))?;
        fs::create_dir_all(&output_dir)?;

        let source_lang = opt_string(&request.options, "source_lang")?;
        let target_lang = opt_string(&request.options, "target_lang")?;
        let ocr_provider = opt_string(&request.options, "ocr_provider")?;
        let api_key = opt_string(&request.options, "api_key")?;
        let ocr_config = opt_object(&request.options, "ocr_provider_config")?;
        let bundle_dir = opt_string(&request.options, "bundle_dir")?.map(PathBuf::from);
        let layout_only = opt_bool(&request.options, "layout_only")?.unwrap_or(false);
        let preview = opt_bool(&request.options, "preview")?;
        let preview_pages = opt_page_list(&request.options, "preview_pages")?;
        let font_path = match (
            opt_string(&request.options, "font_path")?,
            opt_string(&request.options, "font")?,
        ) {
            (Some(first), Some(second)) if first != second => {
                return Err(SdkError::invalid("pass only one of `font_path` or `font`"));
            }
            (Some(path), _) | (_, Some(path)) => Some(PathBuf::from(path)),
            (None, None) => None,
        };

        let mut envs: Vec<(String, String)> = Vec::new();
        if let Some(key) = api_key.as_deref() {
            if !key.is_empty() {
                envs.push(("PAPERFORGE_TRANS_API_KEY".to_string(), key.to_string()));
            }
        }
        let glossary_path = match request.options.get("glossary") {
            None | Some(Value::Null) => None,
            Some(Value::String(path)) => {
                let path = PathBuf::from(path);
                if !path.is_file() {
                    return Err(SdkError::not_found(format!(
                        "glossary file not found: {}",
                        path.display()
                    )));
                }
                Some((path, None))
            }
            Some(Value::Object(object)) => {
                let (path, guard) = write_secret_temp_json_with_fallback(
                    "glossary",
                    &ctx.job_id,
                    object,
                    Some(&output_dir),
                )?;
                Some((path, Some(guard)))
            }
            Some(_) => {
                return Err(SdkError::invalid(
                    "option `glossary` must be a path string or a JSON object",
                ));
            }
        };

        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("trans.translate".to_string()),
        );
        started.insert(
            "pdf".to_string(),
            Value::String(pdf.to_string_lossy().into_owned()),
        );
        started.insert(
            "output_dir".to_string(),
            Value::String(output_dir.to_string_lossy().into_owned()),
        );
        if let Some(lang) = source_lang.as_deref() {
            started.insert("source_lang".to_string(), Value::String(lang.to_string()));
        }
        if let Some(lang) = target_lang.as_deref() {
            started.insert("target_lang".to_string(), Value::String(lang.to_string()));
        }
        ctx.emit("translate", EVENT_STATE_STARTED, started);

        let mut command = self.command.command();
        command
            .arg("translate")
            .arg(&pdf)
            .arg("--output")
            .arg(&output_dir)
            .arg("--events")
            .arg("--cancel-stdin");
        if let Some(value) = opt_string(&request.options, "provider")? {
            command.arg("--provider").arg(value);
        }
        if let Some(value) = opt_string(&request.options, "base_url")? {
            command.arg("--base-url").arg(value);
        }
        if let Some(value) = opt_string(&request.options, "model")? {
            command.arg("--model").arg(value);
        }
        if let Some(value) = opt_string(&request.options, "config_path")? {
            command.arg("--config").arg(value);
        }
        if let Some(provider) = ocr_provider.as_deref() {
            command.arg("--ocr-provider").arg(provider);
        }
        let mut _ocr_config_guard = None;
        if let Some(config) = ocr_config {
            if !config.is_empty() {
                if self.supports_ocr_config_file() {
                    let (path, guard) = write_secret_temp_json_with_fallback(
                        "trans-ocr-config",
                        &ctx.job_id,
                        config,
                        Some(&output_dir),
                    )?;
                    command.arg("--ocr-config-file").arg(&path);
                    _ocr_config_guard = Some(guard);
                } else {
                    command
                        .arg("--ocr-config")
                        .arg(Value::Object(config.clone()).to_string());
                }
            }
        }
        if let Some(lang) = source_lang.as_deref() {
            command.arg("--from").arg(lang);
        }
        if let Some(lang) = target_lang.as_deref() {
            command.arg("--to").arg(lang);
        }
        if let Some(bundle) = bundle_dir.as_deref() {
            command.arg("--bundle").arg(bundle);
        }
        if let Some((path, _guard)) = glossary_path.as_ref() {
            command.arg("--glossary").arg(path);
        }
        if let Some(font) = font_path.as_deref() {
            command.arg("--font").arg(font);
        }
        if layout_only {
            command.arg("--layout-only");
        }
        if preview == Some(false) {
            command.arg("--no-preview");
        }
        if let Some(pages) = preview_pages.as_ref() {
            command.arg("--preview-pages").arg(
                pages
                    .iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }

        let mut unparsed_lines: Vec<String> = Vec::new();
        let cancel = ctx.cancel.clone();
        let timeout = ctx.timeout;
        let merged_envs = ctx.merged_envs(&envs);
        let cwd = ctx.cwd.clone();
        let output = {
            let emitter = &mut ctx.emitter;
            let mut on_line = |line: &str| {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    return;
                }
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(Value::Object(object)) => {
                        if let Some(event_name) = object.get("event").and_then(Value::as_str) {
                            let (stage, state) = map_trans_event(event_name);
                            emitter.emit(stage, state, object);
                        } else {
                            unparsed_lines.push(trimmed.to_string());
                        }
                    }
                    _ => unparsed_lines.push(trimmed.to_string()),
                }
            };
            run_process_in_dir(
                &mut command,
                cancel,
                timeout,
                true,
                &merged_envs,
                cwd.as_deref(),
                &mut on_line,
            )?
        };

        if output.cancelled || output.returncode == Some(130) {
            return Err(SdkError::Cancelled("trans.translate cancelled".to_string()));
        }
        if output.timed_out {
            return Err(SdkError::Timeout("trans.translate timed out".to_string()));
        }
        if output.returncode != Some(0) {
            return Err(process_failure("trans.translate", output));
        }

        let translation_path = output_dir.join("translation.json");
        let translation_text = fs::read_to_string(&translation_path).map_err(|error| {
            SdkError::internal(format!(
                "trans.translate succeeded but could not read {}: {error}",
                translation_path.display()
            ))
        })?;
        let translation: Value = serde_json::from_str(&translation_text)?;
        let translation_obj = translation
            .as_object()
            .ok_or_else(|| SdkError::internal("translation.json must be a JSON object"))?;

        let mut metadata = Map::new();
        for key in [
            "schema_version",
            "doc_id",
            "source_pdf",
            "source_lang",
            "target_lang",
            "provider",
            "layout_scale",
            "extension_pages",
            "overflow",
        ] {
            if let Some(value) = translation_obj.get(key) {
                metadata.insert(key.to_string(), value.clone());
            }
        }
        metadata.insert(
            "output_dir".to_string(),
            Value::String(output_dir.to_string_lossy().into_owned()),
        );
        let effective_bundle = translation_obj
            .get("bundle_dir")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| bundle_dir.clone())
            .unwrap_or_else(|| output_dir.join("ocr_bundle"));
        metadata.insert(
            "bundle_dir".to_string(),
            Value::String(effective_bundle.to_string_lossy().into_owned()),
        );

        let mut warnings = value_string_list(translation_obj.get("warnings"));
        warnings.extend(
            unparsed_lines
                .into_iter()
                .map(|line| format!("unparsed stdout: {line}")),
        );
        let overflow = translation_obj
            .get("overflow")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if overflow {
            warnings.push("Typesetting overflow detected; inspect translation.json".to_string());
        }

        let mut artifacts: Vec<Artifact> = Vec::new();
        let translated_pdf = output_dir.join("translated.pdf");
        if let Some(artifact) = artifact_for_existing_with_mode(
            "translated_pdf",
            &translated_pdf,
            "application/pdf",
            ctx.hash_mode,
        )? {
            artifacts.push(artifact);
        }
        if let Some(artifact) = artifact_for_existing_with_mode(
            "layout_json",
            &output_dir.join("layout.json"),
            "application/json",
            ctx.hash_mode,
        )? {
            artifacts.push(artifact);
        }
        if let Some(artifact) = artifact_for_existing_with_mode(
            "translation_json",
            &translation_path,
            "application/json",
            ctx.hash_mode,
        )? {
            artifacts.push(artifact);
        }
        let previews_dir = output_dir.join("previews");
        if previews_dir.is_dir() {
            let mut previews: Vec<PathBuf> = fs::read_dir(&previews_dir)?
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    path.extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
                })
                .collect();
            previews.sort();
            for path in previews {
                if let Some(artifact) = artifact_for_existing_with_mode(
                    "preview_png",
                    &path,
                    "image/png",
                    ctx.hash_mode,
                )? {
                    artifacts.push(artifact);
                }
            }
        }
        if effective_bundle.join("bundle.manifest.json").is_file() {
            artifacts.push(artifact_for_dir(
                "document_bundle",
                &effective_bundle,
                Map::new(),
            )?);
        }

        let mut status = STATUS_SUCCEEDED.to_string();
        if !layout_only && !translated_pdf.is_file() {
            status = STATUS_PARTIAL.to_string();
            warnings.push("translated.pdf was not produced".to_string());
        }

        let mut metrics = Map::new();
        if let Some(performance) = translation_obj
            .get("performance")
            .and_then(Value::as_object)
        {
            if let Some(total) = performance.get("total_ms") {
                metrics.insert("tool_total_ms".to_string(), total.clone());
            }
            if let Some(stages) = performance.get("stages") {
                metrics.insert("stages".to_string(), stages.clone());
            }
        }

        let mut done = Map::new();
        for key in [
            "doc_id",
            "source_lang",
            "target_lang",
            "provider",
            "extension_pages",
        ] {
            if let Some(value) = translation_obj.get(key) {
                done.insert(key.to_string(), value.clone());
            }
        }
        done.insert(
            "translated_pdf".to_string(),
            Value::String(translated_pdf.to_string_lossy().into_owned()),
        );
        ctx.emit("translate", EVENT_STATE_DONE, done);

        Ok(ctx.finish(&status, artifacts, metrics, warnings, None, metadata))
    }

    fn run_doctor(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, TRANS_DOCTOR_OPTIONS, "trans.doctor")?;
        ctx.check_cancelled()?;
        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("trans.doctor".to_string()),
        );
        ctx.emit("doctor", EVENT_STATE_STARTED, started);

        let mut command = self.command.command();
        command.arg("doctor").arg("--json");
        if let Some(config) = opt_string(&request.options, "config_path")? {
            command.arg("--config").arg(config);
        }
        if let Some(base_url) = opt_string(&request.options, "base_url")? {
            command.arg("--base-url").arg(base_url);
        }
        if let Some(model) = opt_string(&request.options, "model")? {
            command.arg("--model").arg(model);
        }
        if let Some(output) = opt_string(&request.options, "output")? {
            command.arg("--output").arg(output);
        } else if let Some(output_dir) = request.output_dir.as_deref() {
            command.arg("--output").arg(output_dir);
        }

        let (output, stdout) = run_capture_in_dir(
            &mut command,
            ctx.cancel.clone(),
            ctx.timeout,
            &ctx.envs,
            ctx.cwd.as_deref(),
        )?;
        if output.cancelled || output.returncode == Some(130) {
            return Err(SdkError::Cancelled("trans.doctor cancelled".to_string()));
        }
        if output.timed_out {
            return Err(SdkError::Timeout("trans.doctor timed out".to_string()));
        }
        let parsed: Option<Value> = serde_json::from_str(stdout.trim()).ok();
        let Some(report) = parsed else {
            if output.returncode != Some(0) {
                return Err(process_failure("trans.doctor", output));
            }
            return Err(SdkError::internal("trans.doctor returned invalid JSON"));
        };
        let report_obj = report
            .as_object()
            .ok_or_else(|| SdkError::internal("trans.doctor response must be a JSON object"))?
            .clone();
        let ok = report_obj
            .get("ok")
            .and_then(Value::as_bool)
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
                "paperforge-trans doctor reported a degraded runtime",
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

impl ToolAdapter for TransAdapter {
    fn tool_name(&self) -> &str {
        "trans"
    }

    fn capability(&self) -> ToolCapability {
        probe_tool("trans", &self.command, TRANS_OPERATIONS)
    }

    fn run(&self, request: &ToolRequest, ctx: &mut RunContext<'_>) -> Result<RunResult, SdkError> {
        match request.operation.as_str() {
            "trans.translate" => self.run_translate(request, ctx),
            "trans.doctor" => self.run_doctor(request, ctx),
            other => Err(SdkError::invalid(format!(
                "unsupported operation `{other}` for trans (expected trans.translate or trans.doctor)"
            ))),
        }
    }
}

fn map_trans_event(event: &str) -> (&'static str, &'static str) {
    match event {
        "ocr_start" => ("ocr", EVENT_STATE_STARTED),
        "ocr_progress" => ("ocr", EVENT_STATE_PROGRESS),
        "ocr_done" => ("ocr", EVENT_STATE_DONE),
        "layout_done" => ("layout", EVENT_STATE_DONE),
        "translate_start" => ("translate", EVENT_STATE_STARTED),
        "translate_progress" => ("translate", EVENT_STATE_PROGRESS),
        "translate_done" | "translated" => ("translate", EVENT_STATE_DONE),
        "typeset_done" => ("typeset", EVENT_STATE_DONE),
        "composed" => ("compose", EVENT_STATE_DONE),
        "previews_done" => ("preview", EVENT_STATE_DONE),
        "artifacts_written" => ("artifacts", EVENT_STATE_DONE),
        "cancelled" => ("run", crate::models::EVENT_STATE_CANCELLED),
        _ => ("tool", EVENT_STATE_PROGRESS),
    }
}
