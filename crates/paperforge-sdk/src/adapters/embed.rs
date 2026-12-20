//! PaperForge-embed adapter. Invokes the `paperforge-embed` CLI and consumes its
//! Protocol 0.1.0 JSON envelopes and stderr JSONL progress events.

use serde_json::{Map, Value};
use std::path::PathBuf;
use std::sync::OnceLock;

use super::{probe_help_text, probe_tool, process_failure, ToolAdapter};
use crate::artifacts::{artifact_for_file_with_mode, ArtifactHashMode};
use crate::context::RunContext;
use crate::error::{redact_secrets, SdkError};
use crate::models::{
    Artifact, ErrorInfo, RunResult, ToolCapability, ToolRequest, EVENT_STATE_CANCELLED,
    EVENT_STATE_DONE, EVENT_STATE_FAILED, EVENT_STATE_PROGRESS, EVENT_STATE_STARTED,
    STATUS_CANCELLED, STATUS_FAILED, STATUS_SUCCEEDED,
};
use crate::options::{input_path, input_string, opt_bool, opt_string, opt_u64, reject_unknown};
use crate::process::{
    run_capture_in_dir, run_process_with_stderr_in_dir, ProcessOutput, ToolCommand,
};

const EMBED_OPERATIONS: &[&str] = &[
    "embed.index",
    "embed.search",
    "embed.relations",
    "embed.models",
    "embed.doctor",
];
const EMBED_INDEX_OPTIONS: &[&str] = &[
    "db",
    "provider",
    "model_dir",
    "model",
    "base_url",
    "dim",
    "batch_size",
    "api_key",
    "progress",
];
const EMBED_SEARCH_OPTIONS: &[&str] = &[
    "query",
    "db",
    "mode",
    "doc_id",
    "kind",
    "limit",
    "offset",
    "max_per_doc",
    "rewrite",
    "rerank",
    "provider",
    "model_dir",
    "model",
    "base_url",
    "dim",
    "batch_size",
    "api_key",
];
const EMBED_RELATIONS_OPTIONS: &[&str] = &["doc_id", "db", "limit"];
const EMBED_MODELS_OPTIONS: &[&str] = &["model_dir", "no_hash"];
const EMBED_DOCTOR_OPTIONS: &[&str] = &["model_dir"];

const EXIT_CANCELLED: i32 = 130;

pub(crate) struct EmbedAdapter {
    command: ToolCommand,
    index_cancel_stdin_supported: OnceLock<bool>,
}

impl EmbedAdapter {
    pub(crate) fn new(command: ToolCommand) -> Self {
        Self {
            command,
            index_cancel_stdin_supported: OnceLock::new(),
        }
    }

    fn supports_index_cancel_stdin(&self) -> bool {
        *self
            .index_cancel_stdin_supported
            .get_or_init(|| probe_help_text(&self.command, "index").contains("--cancel-stdin"))
    }

    fn resolve_db_path(request: &ToolRequest, operation: &str) -> Result<PathBuf, SdkError> {
        let from_opt = opt_string(&request.options, "db")?
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from);
        if let Some(path) = from_opt {
            return Ok(path);
        }
        if let Some(path) = input_path(&request.input, &["db"])? {
            return Ok(path);
        }
        Err(SdkError::invalid(format!(
            "{operation} requires option `db` (or input.db)"
        )))
    }

    fn api_key_env(options: &Map<String, Value>) -> Result<Vec<(String, String)>, SdkError> {
        let mut envs = Vec::new();
        if let Some(key) = opt_string(options, "api_key")? {
            if !key.is_empty() {
                envs.push(("PAPERFORGE_EMBED_API_KEY".to_string(), key));
            }
        }
        Ok(envs)
    }

    fn run_index(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, EMBED_INDEX_OPTIONS, "embed.index")?;
        let input_jsonl = input_path(&request.input, &["path", "input_path"])?
            .ok_or_else(|| SdkError::invalid("embed.index requires input.path"))?;
        let db_path = Self::resolve_db_path(request, "embed.index")?;
        let provider = opt_string(&request.options, "provider")?;
        let progress = opt_bool(&request.options, "progress")?.unwrap_or(true);
        let extra_envs = Self::api_key_env(&request.options)?;
        let merged_envs = ctx.merged_envs(&extra_envs);
        let supports_cancel_stdin = self.supports_index_cancel_stdin();

        ctx.check_cancelled()?;
        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("embed.index".to_string()),
        );
        started.insert(
            "input_path".to_string(),
            Value::String(input_jsonl.to_string_lossy().into_owned()),
        );
        started.insert(
            "db".to_string(),
            Value::String(db_path.to_string_lossy().into_owned()),
        );
        if let Some(provider) = provider.as_deref() {
            started.insert("provider".to_string(), Value::String(provider.to_string()));
        }
        ctx.emit("index", EVENT_STATE_STARTED, started);

        let mut command = self.command.command();
        command
            .arg("index")
            .arg(&input_jsonl)
            .arg("--db")
            .arg(&db_path)
            .arg("--json")
            .arg("--job-id")
            .arg(&ctx.job_id);
        if let Some(value) = provider {
            command.arg("--provider").arg(value);
        }
        if let Some(value) = opt_string(&request.options, "model_dir")? {
            command.arg("--model-dir").arg(value);
        }
        if let Some(value) = opt_string(&request.options, "model")? {
            command.arg("--model").arg(value);
        }
        if let Some(value) = opt_string(&request.options, "base_url")? {
            command.arg("--base-url").arg(value);
        }
        if let Some(value) = opt_u64(&request.options, "dim")? {
            command.arg("--dim").arg(value.to_string());
        }
        if let Some(value) = opt_u64(&request.options, "batch_size")? {
            command.arg("--batch-size").arg(value.to_string());
        }
        if progress {
            command.arg("--progress");
        }
        if supports_cancel_stdin {
            command.arg("--cancel-stdin");
        }

        let cancel = ctx.cancel.clone();
        let timeout = ctx.timeout;
        let cwd = ctx.cwd.clone();
        let mut stdout_lines = Vec::new();
        let mut on_stdout = |line: &str| {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                stdout_lines.push(trimmed.to_string());
            }
        };
        let mut on_stderr = |line: &str| {
            forward_progress_event(line, ctx);
        };
        let output = run_process_with_stderr_in_dir(
            &mut command,
            cancel,
            timeout,
            supports_cancel_stdin,
            &merged_envs,
            cwd.as_deref(),
            &mut on_stdout,
            &mut on_stderr,
        )?;
        let stdout = stdout_lines.join("\n");
        let result = finish_embed_result("embed.index", output, &stdout, ctx)?;
        if result.status == STATUS_SUCCEEDED {
            let mut done = Map::new();
            done.insert(
                "artifacts".to_string(),
                Value::from(result.artifacts.len() as u64),
            );
            ctx.emit("index", EVENT_STATE_DONE, done);
        } else if result.status == STATUS_CANCELLED {
            let mut payload = Map::new();
            payload.insert(
                "status".to_string(),
                Value::String(STATUS_CANCELLED.to_string()),
            );
            ctx.emit("index", EVENT_STATE_CANCELLED, payload);
        }
        Ok(result)
    }

    fn run_search(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, EMBED_SEARCH_OPTIONS, "embed.search")?;
        let query = match opt_string(&request.options, "query")? {
            Some(query) if !query.trim().is_empty() => query,
            _ => input_string(&request.input, "query")?
                .filter(|query| !query.trim().is_empty())
                .ok_or_else(|| SdkError::invalid("embed.search requires query"))?,
        };
        let db_path = Self::resolve_db_path(request, "embed.search")?;
        let extra_envs = Self::api_key_env(&request.options)?;
        let merged_envs = ctx.merged_envs(&extra_envs);

        ctx.check_cancelled()?;
        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("embed.search".to_string()),
        );
        started.insert("query".to_string(), Value::String(query.clone()));
        ctx.emit("search", EVENT_STATE_STARTED, started);

        let mut command = self.command.command();
        command
            .arg("search")
            .arg(&query)
            .arg("--db")
            .arg(&db_path)
            .arg("--json")
            .arg("--job-id")
            .arg(&ctx.job_id);
        if let Some(value) = opt_string(&request.options, "mode")? {
            command.arg("--mode").arg(value);
        }
        if let Some(value) = opt_string(&request.options, "doc_id")? {
            command.arg("--doc-id").arg(value);
        }
        if let Some(value) = opt_string(&request.options, "kind")? {
            command.arg("--kind").arg(value);
        }
        if let Some(value) = opt_u64(&request.options, "limit")? {
            command.arg("--limit").arg(value.to_string());
        }
        if let Some(value) = opt_u64(&request.options, "offset")? {
            command.arg("--offset").arg(value.to_string());
        }
        if let Some(value) = opt_u64(&request.options, "max_per_doc")? {
            command.arg("--max-per-doc").arg(value.to_string());
        }
        if opt_bool(&request.options, "rewrite")?.unwrap_or(false) {
            command.arg("--rewrite");
        }
        if opt_bool(&request.options, "rerank")?.unwrap_or(false) {
            command.arg("--rerank");
        }
        if let Some(value) = opt_string(&request.options, "provider")? {
            command.arg("--provider").arg(value);
        }
        if let Some(value) = opt_string(&request.options, "model_dir")? {
            command.arg("--model-dir").arg(value);
        }
        if let Some(value) = opt_string(&request.options, "model")? {
            command.arg("--model").arg(value);
        }
        if let Some(value) = opt_string(&request.options, "base_url")? {
            command.arg("--base-url").arg(value);
        }
        if let Some(value) = opt_u64(&request.options, "dim")? {
            command.arg("--dim").arg(value.to_string());
        }
        if let Some(value) = opt_u64(&request.options, "batch_size")? {
            command.arg("--batch-size").arg(value.to_string());
        }

        let (output, stdout) = run_capture_in_dir(
            &mut command,
            ctx.cancel.clone(),
            ctx.timeout,
            &merged_envs,
            ctx.cwd.as_deref(),
        )?;
        let result = finish_embed_result("embed.search", output, &stdout, ctx)?;
        if result.status == STATUS_SUCCEEDED {
            let mut done = Map::new();
            if let Some(count) = result.metrics.get("hit_count") {
                done.insert("hit_count".to_string(), count.clone());
            }
            ctx.emit("search", EVENT_STATE_DONE, done);
        }
        Ok(result)
    }

    fn run_relations(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, EMBED_RELATIONS_OPTIONS, "embed.relations")?;
        let doc_id = match opt_string(&request.options, "doc_id")? {
            Some(id) if !id.trim().is_empty() => id,
            _ => input_string(&request.input, "doc_id")?
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| SdkError::invalid("embed.relations requires doc_id"))?,
        };
        let db_path = Self::resolve_db_path(request, "embed.relations")?;

        ctx.check_cancelled()?;
        let mut command = self.command.command();
        command
            .arg("relations")
            .arg(&doc_id)
            .arg("--db")
            .arg(&db_path)
            .arg("--json")
            .arg("--job-id")
            .arg(&ctx.job_id);
        if let Some(value) = opt_u64(&request.options, "limit")? {
            command.arg("--limit").arg(value.to_string());
        }

        let (output, stdout) = run_capture_in_dir(
            &mut command,
            ctx.cancel.clone(),
            ctx.timeout,
            &ctx.envs,
            ctx.cwd.as_deref(),
        )?;
        finish_embed_result("embed.relations", output, &stdout, ctx)
    }

    fn run_models(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, EMBED_MODELS_OPTIONS, "embed.models")?;
        ctx.check_cancelled()?;

        let mut command = self.command.command();
        command
            .arg("models")
            .arg("--json")
            .arg("--job-id")
            .arg(&ctx.job_id);
        if let Some(value) = opt_string(&request.options, "model_dir")? {
            command.arg("--model-dir").arg(value);
        }
        if opt_bool(&request.options, "no_hash")?.unwrap_or(false) {
            command.arg("--no-hash");
        }

        let (output, stdout) = run_capture_in_dir(
            &mut command,
            ctx.cancel.clone(),
            ctx.timeout,
            &ctx.envs,
            ctx.cwd.as_deref(),
        )?;
        finish_embed_result("embed.models", output, &stdout, ctx)
    }

    fn run_doctor(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, EMBED_DOCTOR_OPTIONS, "embed.doctor")?;
        ctx.check_cancelled()?;

        let mut command = self.command.command();
        command
            .arg("doctor")
            .arg("--json")
            .arg("--job-id")
            .arg(&ctx.job_id);
        if let Some(value) = opt_string(&request.options, "model_dir")? {
            command.arg("--model-dir").arg(value);
        }

        let (output, stdout) = run_capture_in_dir(
            &mut command,
            ctx.cancel.clone(),
            ctx.timeout,
            &ctx.envs,
            ctx.cwd.as_deref(),
        )?;
        finish_embed_result("embed.doctor", output, &stdout, ctx)
    }
}

impl ToolAdapter for EmbedAdapter {
    fn tool_name(&self) -> &str {
        "embed"
    }

    fn capability(&self) -> ToolCapability {
        probe_tool("embed", &self.command, EMBED_OPERATIONS)
    }

    fn run(&self, request: &ToolRequest, ctx: &mut RunContext<'_>) -> Result<RunResult, SdkError> {
        match request.operation.as_str() {
            "embed.index" => self.run_index(request, ctx),
            "embed.search" => self.run_search(request, ctx),
            "embed.relations" => self.run_relations(request, ctx),
            "embed.models" => self.run_models(request, ctx),
            "embed.doctor" => self.run_doctor(request, ctx),
            other => Err(SdkError::invalid(format!(
                "unsupported embed operation `{other}`"
            ))),
        }
    }
}

fn forward_progress_event(line: &str, ctx: &mut RunContext<'_>) {
    let trimmed = line.trim();
    if trimmed.is_empty() || !trimmed.starts_with('{') {
        return;
    }
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
        return;
    };
    let Some(stage) = obj.get("stage").and_then(Value::as_str) else {
        return;
    };
    let Some(state) = obj.get("state").and_then(Value::as_str) else {
        return;
    };
    let mut payload = obj
        .get("payload")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(event_name) = obj.get("event").and_then(Value::as_str) {
        payload
            .entry("event".to_string())
            .or_insert_with(|| Value::String(event_name.to_string()));
    }
    let mapped_state = match state {
        EVENT_STATE_STARTED
        | EVENT_STATE_PROGRESS
        | EVENT_STATE_DONE
        | EVENT_STATE_FAILED
        | EVENT_STATE_CANCELLED => state,
        _ => EVENT_STATE_PROGRESS,
    };
    ctx.emit(stage, mapped_state, payload);
}

fn finish_embed_result(
    operation: &str,
    output: ProcessOutput,
    stdout: &str,
    ctx: &RunContext<'_>,
) -> Result<RunResult, SdkError> {
    if output.timed_out {
        return Err(SdkError::Timeout(format!("{operation} timed out")));
    }

    let trimmed = stdout.trim();
    let parsed_envelope = if trimmed.is_empty() {
        None
    } else {
        trimmed
            .lines()
            .rev()
            .find_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
            .and_then(|value| value.as_object().cloned())
    };

    if output.cancelled || output.returncode == Some(EXIT_CANCELLED) {
        let error =
            ErrorInfo::new("cancelled", format!("{operation} cancelled")).with_stage(operation);
        let mut metrics = Map::new();
        metrics.insert("duration_ms".to_string(), Value::from(ctx.elapsed_ms()));
        return Ok(ctx.finish(
            STATUS_CANCELLED,
            Vec::new(),
            metrics,
            Vec::new(),
            Some(error),
            Map::new(),
        ));
    }

    if let Some(obj) = parsed_envelope {
        let status = obj
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or(if output.returncode == Some(0) {
                STATUS_SUCCEEDED
            } else {
                STATUS_FAILED
            })
            .to_string();
        let metrics = obj
            .get("metrics")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let metadata = obj
            .get("metadata")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let warnings = obj
            .get("warnings")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let artifacts = parse_artifacts(obj.get("artifacts"), ctx.hash_mode);
        let error = obj.get("error").and_then(parse_error_info);
        if output.returncode != Some(0) && status == STATUS_SUCCEEDED {
            return Err(process_failure(operation, output));
        }
        return Ok(ctx.finish(&status, artifacts, metrics, warnings, error, metadata));
    }

    if output.returncode != Some(0) {
        return Err(process_failure(operation, output));
    }

    Err(SdkError::internal(format!(
        "{operation} returned invalid or empty JSON envelope"
    )))
}

fn parse_artifacts(value: Option<&Value>, hash_mode: ArtifactHashMode) -> Vec<Artifact> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(role) = obj.get("role").and_then(Value::as_str) else {
            continue;
        };
        let Some(raw_path) = obj.get("path").and_then(Value::as_str) else {
            continue;
        };
        let media_type = obj
            .get("media_type")
            .and_then(Value::as_str)
            .unwrap_or("application/octet-stream");
        let path = PathBuf::from(raw_path);
        let metadata = obj
            .get("metadata")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let existing_bytes = obj.get("bytes").and_then(Value::as_u64);
        let existing_sha256 = obj
            .get("sha256")
            .and_then(Value::as_str)
            .map(ToString::to_string);

        let mut artifact = Artifact::new(role, &path, media_type).with_metadata(metadata);
        if let Some(bytes) = existing_bytes {
            artifact = artifact.with_bytes(bytes);
        }
        if let Some(sha) = existing_sha256 {
            artifact = artifact.with_sha256(sha);
        }
        if path.is_file() {
            let need_hash = match hash_mode {
                ArtifactHashMode::Always => true,
                ArtifactHashMode::MissingOnly => artifact.sha256.is_none(),
                ArtifactHashMode::Skip => false,
            };
            let effective_mode = if need_hash {
                ArtifactHashMode::Always
            } else {
                ArtifactHashMode::Skip
            };
            if let Ok(mut enriched) = artifact_for_file_with_mode(
                role,
                &path,
                media_type,
                artifact.metadata.clone(),
                effective_mode,
            ) {
                if !need_hash {
                    enriched.sha256 = artifact.sha256;
                }
                artifact = enriched;
            }
        }
        out.push(artifact);
    }
    out
}

fn parse_error_info(value: &Value) -> Option<ErrorInfo> {
    let obj = value.as_object()?;
    let code = obj.get("code").and_then(Value::as_str)?;
    let message = obj
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut info = ErrorInfo::new(code, redact_secrets(message));
    if let Some(stage) = obj.get("stage").and_then(Value::as_str) {
        info = info.with_stage(stage);
    }
    if let Some(retryable) = obj.get("retryable").and_then(Value::as_bool) {
        info = info.with_retryable(retryable);
    }
    if let Some(remediation) = obj.get("remediation").and_then(Value::as_str) {
        info = info.with_remediation(remediation);
    }
    if let Some(details) = obj.get("details").and_then(Value::as_object) {
        info = info.with_details(details.clone());
    }
    Some(info)
}
