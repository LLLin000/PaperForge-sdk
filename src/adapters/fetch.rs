//! PaperForge-fetch adapter. Invokes the existing `paperforge-fetch` Rust CLI.

use serde_json::{Map, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use super::{probe_tool, process_failure, Adapter};
use crate::artifacts::{absolute_path, artifact_for_dir, artifact_for_existing, artifact_for_file};
use crate::context::RunContext;
use crate::error::SdkError;
use crate::models::{
    Artifact, ErrorInfo, RunResult, ToolCapability, ToolRequest, EVENT_STATE_DONE,
    EVENT_STATE_FAILED, EVENT_STATE_PROGRESS, EVENT_STATE_STARTED, STATUS_FAILED, STATUS_PARTIAL,
};
use crate::options::{
    input_path, input_string, input_string_list, opt_bool, opt_i64, opt_string, opt_string_list,
    opt_u64, reject_unknown,
};
use crate::process::{run_capture, run_process, ProcessOutput, ToolCommand};

const FETCH_OPERATIONS: &[&str] = &[
    "fetch.search",
    "fetch.fetch",
    "fetch.render_pdf",
    "fetch.export_paperforge",
    "fetch.doctor",
];
const FETCH_SEARCH_OPTIONS: &[&str] = &[
    "query",
    "year_from",
    "year_to",
    "oa",
    "journal",
    "author",
    "sources",
    "sort",
    "limit",
    "out",
];
const FETCH_FETCH_OPTIONS: &[&str] = &[
    "dry_run",
    "browser",
    "interactive",
    "manual_timeout_secs",
    "ensure_pdf",
    "filename_template",
    "report_dir",
    "zotero_attach",
    "collection",
    "institution",
    "use_daemon",
    "daemon_addr",
];
const FETCH_RENDER_OPTIONS: &[&str] = &["out", "browser_pdf"];
const FETCH_EXPORT_OPTIONS: &[&str] = &["job_id", "no_copy", "no_md", "browser_pdf"];

const SUCCESS_STATUSES: &[&str] = &[
    "FOUND_LOCAL",
    "FETCHED_OA",
    "FETCHED_TDM",
    "FETCHED_INSTITUTION",
    "FETCHED_BROWSER",
];

pub(crate) struct FetchAdapter {
    command: ToolCommand,
}

impl FetchAdapter {
    pub(crate) fn new(command: ToolCommand) -> Self {
        Self { command }
    }

    fn run_search(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, FETCH_SEARCH_OPTIONS, "fetch.search")?;
        let query = match opt_string(&request.options, "query")? {
            Some(query) if !query.trim().is_empty() => query,
            _ => input_string(&request.input, "query")?
                .filter(|query| !query.trim().is_empty())
                .ok_or_else(|| SdkError::invalid("fetch.search requires query"))?,
        };

        ctx.check_cancelled()?;
        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("fetch.search".to_string()),
        );
        started.insert("query".to_string(), Value::String(query.clone()));
        ctx.emit("search", EVENT_STATE_STARTED, started);

        let mut command = self.command.command();
        command.arg("search").arg(&query).arg("--json");
        if let Some(year) = opt_i64(&request.options, "year_from")? {
            command.arg("--year-from").arg(year.to_string());
        }
        if let Some(year) = opt_i64(&request.options, "year_to")? {
            command.arg("--year-to").arg(year.to_string());
        }
        if opt_bool(&request.options, "oa")?.unwrap_or(false) {
            command.arg("--oa");
        }
        if let Some(value) = opt_string(&request.options, "journal")? {
            command.arg("--journal").arg(value);
        }
        if let Some(value) = opt_string(&request.options, "author")? {
            command.arg("--author").arg(value);
        }
        if let Some(sources) = opt_string_list(&request.options, "sources")? {
            command.arg("--sources").arg(sources.join(","));
        }
        if let Some(sort) = opt_string(&request.options, "sort")? {
            command.arg("--sort").arg(sort);
        }
        if let Some(limit) = opt_u64(&request.options, "limit")? {
            command.arg("--limit").arg(limit.to_string());
        }
        let out_path = opt_string(&request.options, "out")?.map(PathBuf::from);
        if let Some(path) = out_path.as_deref() {
            command.arg("--out").arg(path);
        }

        let (output, stdout) = run_capture(&mut command, ctx.cancel.clone(), ctx.timeout, &[])?;
        check_process("fetch.search", output)?;
        let payload: Value = serde_json::from_str(stdout.trim()).map_err(|error| {
            SdkError::internal(format!("fetch.search returned invalid JSON: {error}"))
        })?;
        let payload_obj = payload
            .as_object()
            .ok_or_else(|| SdkError::internal("fetch.search response must be a JSON object"))?;

        let mut artifacts = Vec::new();
        let mut metadata = Map::new();
        for key in [
            "query",
            "total_estimated",
            "elapsed_ms",
            "source_stats",
            "hits",
        ] {
            if let Some(value) = payload_obj.get(key) {
                metadata.insert(key.to_string(), value.clone());
            }
        }
        if let Some(output_dir) = request.output_dir.as_deref() {
            fs::create_dir_all(output_dir)?;
            let path = output_dir.join("search.json");
            fs::write(&path, serde_json::to_string_pretty(&payload)?)?;
            artifacts.push(artifact_for_file(
                "search_results_json",
                &path,
                "application/json",
                Map::new(),
            )?);
        }
        if let Some(path) = out_path.as_deref() {
            if let Some(artifact) = artifact_for_existing("identifier_queue", path, "text/plain")? {
                artifacts.push(artifact);
            }
        }

        let mut done = Map::new();
        if let Some(value) = payload_obj.get("query") {
            done.insert("query".to_string(), value.clone());
        }
        if let Some(value) = payload_obj.get("total_estimated") {
            done.insert("total_estimated".to_string(), value.clone());
        }
        if let Some(value) = payload_obj.get("elapsed_ms") {
            done.insert("elapsed_ms".to_string(), value.clone());
        }
        ctx.emit("search", EVENT_STATE_DONE, done);
        Ok(ctx.finish_ok(artifacts, Map::new(), Vec::new(), metadata))
    }

    fn run_fetch(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, FETCH_FETCH_OPTIONS, "fetch.fetch")?;
        let identifiers = input_string_list(&request.input, "identifiers")?.unwrap_or_default();
        let input_file = input_path(&request.input, &["path", "input"])?;
        if identifiers.is_empty() && input_file.is_none() {
            return Err(SdkError::invalid(
                "fetch.fetch requires input.identifiers or input.path",
            ));
        }
        if let Some(path) = input_file.as_deref() {
            if !path.is_file() {
                return Err(SdkError::not_found(format!(
                    "input file not found: {}",
                    path.display()
                )));
            }
        }
        let dry_run = opt_bool(&request.options, "dry_run")?.unwrap_or(false);

        ctx.check_cancelled()?;
        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("fetch.fetch".to_string()),
        );
        started.insert(
            "identifiers".to_string(),
            Value::from(identifiers.len() as u64),
        );
        started.insert("dry_run".to_string(), Value::Bool(dry_run));
        ctx.emit("fetch", EVENT_STATE_STARTED, started);

        let mut command = self.command.command();
        command.arg("fetch");
        for identifier in &identifiers {
            command.arg(identifier);
        }
        if let Some(path) = input_file.as_deref() {
            command.arg("--input").arg(path);
        }
        if let Some(output_dir) = request.output_dir.as_deref() {
            fs::create_dir_all(output_dir)?;
            command.arg("--output-dir").arg(output_dir);
        }
        if dry_run {
            command.arg("--dry-run");
        }
        if opt_bool(&request.options, "browser")?.unwrap_or(false) {
            command.arg("--browser");
        }
        if opt_bool(&request.options, "interactive")?.unwrap_or(false) {
            command.arg("--interactive");
        }
        if let Some(secs) = opt_u64(&request.options, "manual_timeout_secs")? {
            command.arg("--manual-timeout-secs").arg(secs.to_string());
        }
        if opt_bool(&request.options, "ensure_pdf")?.unwrap_or(false) {
            command.arg("--ensure-pdf");
        }
        if let Some(template) = opt_string(&request.options, "filename_template")? {
            command.arg("--filename-template").arg(template);
        }
        if let Some(report_dir) = opt_string(&request.options, "report_dir")? {
            command.arg("--report-dir").arg(report_dir);
        }
        if opt_bool(&request.options, "zotero_attach")?.unwrap_or(false) {
            command.arg("--zotero-attach");
        }
        if let Some(collection) = opt_string(&request.options, "collection")? {
            command.arg("--collection").arg(collection);
        }
        if opt_bool(&request.options, "institution")?.unwrap_or(false) {
            command.arg("--institution");
        }
        if opt_bool(&request.options, "use_daemon")?.unwrap_or(false) {
            command.arg("--use-daemon");
        }
        if let Some(addr) = opt_string(&request.options, "daemon_addr")? {
            command.arg("--daemon-addr").arg(addr);
        }
        command.arg("--jsonl");

        let mut results: Vec<Value> = Vec::new();
        let mut parse_warnings: Vec<String> = Vec::new();
        let cancel = ctx.cancel.clone();
        let timeout = ctx.timeout;
        let output = {
            let emitter = &mut ctx.emitter;
            let mut on_line = |line: &str| {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    return;
                }
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(value) => {
                        let mut payload = Map::new();
                        payload.insert("index".to_string(), Value::from(results.len() as u64 + 1));
                        if let Some(object) = value.as_object() {
                            for key in [
                                "doi", "pmid", "pmcid", "arxiv_id", "input", "status", "message",
                            ] {
                                if let Some(item) = object.get(key) {
                                    payload.insert(key.to_string(), item.clone());
                                }
                            }
                        }
                        results.push(value);
                        emitter.emit("fetch", EVENT_STATE_PROGRESS, payload);
                    }
                    Err(_) => parse_warnings.push(format!("unparsed fetch output line: {trimmed}")),
                }
            };
            run_process(&mut command, cancel, timeout, false, &[], &mut on_line)?
        };
        check_process("fetch.fetch", output)?;

        if dry_run {
            let mut metadata = Map::new();
            metadata.insert("dry_run".to_string(), Value::Bool(true));
            metadata.insert("results".to_string(), Value::Array(results.clone()));
            metadata.insert("total".to_string(), Value::from(results.len() as u64));
            let mut done = Map::new();
            done.insert("dry_run".to_string(), Value::Bool(true));
            done.insert("total".to_string(), Value::from(results.len() as u64));
            ctx.emit("fetch", EVENT_STATE_DONE, done);
            return Ok(ctx.finish_ok(Vec::new(), Map::new(), parse_warnings, metadata));
        }

        let mut artifacts: Vec<Artifact> = Vec::new();
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let mut warnings = parse_warnings;
        let mut success_count = 0usize;
        let mut failed_statuses: Vec<String> = Vec::new();

        for result in &results {
            let status = result
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_uppercase();
            let success = SUCCESS_STATUSES.contains(&status.as_str());
            if success {
                success_count += 1;
            } else {
                failed_statuses.push(status.clone());
                let label = fetch_label(result);
                let message = result.get("message").and_then(Value::as_str).unwrap_or("");
                warnings.push(format!(
                    "{label}: {status}{}{}",
                    if message.is_empty() { "" } else { " — " },
                    message
                ));
            }
            push_fetch_result_artifacts(result, &mut artifacts, &mut seen)?;
        }

        let total = results.len();
        let failed_count = total.saturating_sub(success_count);
        let mut metadata = Map::new();
        metadata.insert("results".to_string(), Value::Array(results.clone()));
        metadata.insert("total".to_string(), Value::from(total as u64));
        metadata.insert("succeeded".to_string(), Value::from(success_count as u64));
        metadata.insert("failed".to_string(), Value::from(failed_count as u64));
        if let Some(output_dir) = request.output_dir.as_deref() {
            metadata.insert(
                "output_dir".to_string(),
                Value::String(output_dir.to_string_lossy().into_owned()),
            );
        }

        let mut done = Map::new();
        done.insert("total".to_string(), Value::from(total as u64));
        done.insert("succeeded".to_string(), Value::from(success_count as u64));
        done.insert("failed".to_string(), Value::from(failed_count as u64));

        if total == 0 {
            let error = ErrorInfo::new("provider_error", "paperforge-fetch returned no results")
                .with_stage("fetch");
            ctx.emit("fetch", EVENT_STATE_FAILED, done);
            return Ok(ctx.finish(
                STATUS_FAILED,
                artifacts,
                Map::new(),
                warnings,
                Some(error),
                metadata,
            ));
        }
        if success_count == total {
            ctx.emit("fetch", EVENT_STATE_DONE, done);
            return Ok(ctx.finish_ok(artifacts, Map::new(), warnings, metadata));
        }
        if success_count > 0 {
            ctx.emit("fetch", EVENT_STATE_DONE, done);
            return Ok(ctx.finish(
                STATUS_PARTIAL,
                artifacts,
                Map::new(),
                warnings,
                None,
                metadata,
            ));
        }

        let first = &results[0];
        let status = failed_statuses.first().map(String::as_str).unwrap_or("");
        let error = fetch_failure_error(first, status);
        ctx.emit("fetch", EVENT_STATE_FAILED, done);
        Ok(ctx.finish(
            STATUS_FAILED,
            artifacts,
            Map::new(),
            warnings,
            Some(error),
            metadata,
        ))
    }

    fn run_render_pdf(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, FETCH_RENDER_OPTIONS, "fetch.render_pdf")?;
        let target = match input_path(&request.input, &["target", "path"])? {
            Some(path) => path.to_string_lossy().into_owned(),
            None => input_string(&request.input, "target")?
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| SdkError::invalid("fetch.render_pdf requires input.target"))?,
        };
        let mut out_path = opt_string(&request.options, "out")?.map(PathBuf::from);
        if out_path.is_none() {
            if let Some(output_dir) = request.output_dir.as_deref() {
                fs::create_dir_all(output_dir)?;
                out_path = Some(output_dir.join("rendered.pdf"));
            }
        }

        ctx.check_cancelled()?;
        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("fetch.render_pdf".to_string()),
        );
        started.insert("target".to_string(), Value::String(target.clone()));
        ctx.emit("render_pdf", EVENT_STATE_STARTED, started);

        let mut command = self.command.command();
        command.arg("render-pdf").arg(&target).arg("--json");
        if let Some(path) = out_path.as_deref() {
            command.arg("--out").arg(path);
        }
        if opt_bool(&request.options, "browser_pdf")?.unwrap_or(false) {
            command.arg("--browser-pdf");
        }
        let (output, stdout) = run_capture(&mut command, ctx.cancel.clone(), ctx.timeout, &[])?;
        check_process("fetch.render_pdf", output)?;
        let payload: Value = serde_json::from_str(stdout.trim()).map_err(|error| {
            SdkError::internal(format!("fetch.render_pdf returned invalid JSON: {error}"))
        })?;
        let payload_obj = payload
            .as_object()
            .ok_or_else(|| SdkError::internal("fetch.render_pdf response must be a JSON object"))?;
        let rendered = payload_obj
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| SdkError::internal("fetch.render_pdf response has no path"))?;
        let rendered_path = PathBuf::from(rendered);
        if !rendered_path.is_file() {
            return Err(SdkError::internal(format!(
                "fetch.render_pdf reported missing output: {}",
                rendered_path.display()
            )));
        }
        let artifact = render_artifact(&rendered_path, payload_obj)?;
        let metadata = payload_obj.clone();
        let mut done = Map::new();
        done.insert("path".to_string(), Value::String(rendered.to_string()));
        if let Some(engine) = payload_obj.get("engine") {
            done.insert("engine".to_string(), engine.clone());
        }
        ctx.emit("render_pdf", EVENT_STATE_DONE, done);
        Ok(ctx.finish_ok(vec![artifact], Map::new(), Vec::new(), metadata))
    }

    fn run_export_paperforge(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(
            &request.options,
            FETCH_EXPORT_OPTIONS,
            "fetch.export_paperforge",
        )?;
        let identifiers = input_string_list(&request.input, "identifiers")?.unwrap_or_default();
        let input_file = input_path(&request.input, &["path", "input"])?;
        let job_id = match opt_string(&request.options, "job_id")? {
            Some(value) => Some(value),
            None => input_string(&request.input, "job_id")?,
        };
        if identifiers.is_empty() && input_file.is_none() && job_id.is_none() {
            return Err(SdkError::invalid(
                "fetch.export_paperforge requires identifiers, input.path, or job_id",
            ));
        }

        ctx.check_cancelled()?;
        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("fetch.export_paperforge".to_string()),
        );
        ctx.emit("export", EVENT_STATE_STARTED, started);

        let mut command = self.command.command();
        command.arg("export-paperforge");
        for identifier in &identifiers {
            command.arg(identifier);
        }
        if let Some(path) = input_file.as_deref() {
            command.arg("--input").arg(path);
        }
        if let Some(job) = job_id.as_deref() {
            command.arg("--job-id").arg(job);
        }
        if let Some(output_dir) = request.output_dir.as_deref() {
            fs::create_dir_all(output_dir)?;
            command.arg("--out-dir").arg(output_dir);
        }
        if opt_bool(&request.options, "no_copy")?.unwrap_or(false) {
            command.arg("--no-copy");
        }
        if opt_bool(&request.options, "no_md")?.unwrap_or(false) {
            command.arg("--no-md");
        }
        if opt_bool(&request.options, "browser_pdf")?.unwrap_or(false) {
            command.arg("--browser-pdf");
        }
        command.arg("--json");

        let (output, stdout) = run_capture(&mut command, ctx.cancel.clone(), ctx.timeout, &[])?;
        check_process("fetch.export_paperforge", output)?;
        let payload: Value = serde_json::from_str(stdout.trim()).map_err(|error| {
            SdkError::internal(format!(
                "fetch.export_paperforge returned invalid JSON: {error}"
            ))
        })?;
        let payload_obj = payload
            .as_object()
            .ok_or_else(|| SdkError::internal("export response must be a JSON object"))?;

        let mut artifacts = Vec::new();
        let mut seen: HashSet<(String, String)> = HashSet::new();
        if let Some(bundle_dir) = payload_obj.get("bundle_dir").and_then(Value::as_str) {
            let bundle_path = PathBuf::from(bundle_dir);
            if bundle_path.is_dir() {
                artifacts.push(artifact_for_dir(
                    "paperforge_bundle",
                    &bundle_path,
                    Map::new(),
                )?);
            }
            if let Some(manifest) = payload_obj.get("manifest_path").and_then(Value::as_str) {
                let manifest_path = PathBuf::from(manifest);
                push_existing_artifact(
                    &mut artifacts,
                    &mut seen,
                    "paperforge_manifest",
                    &manifest_path,
                    "application/json",
                    Map::new(),
                )?;
            }
        }
        if let Some(items) = payload_obj.get("items").and_then(Value::as_array) {
            for item in items {
                if let Some(object) = item.as_object() {
                    push_export_item_artifacts(object, &mut artifacts, &mut seen)?;
                }
            }
        }

        let count = payload_obj
            .get("count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let mut metadata = Map::new();
        for key in [
            "schema",
            "bundle_dir",
            "manifest_path",
            "count",
            "ready_count",
            "synthesized_pdf_count",
        ] {
            if let Some(value) = payload_obj.get(key) {
                metadata.insert(key.to_string(), value.clone());
            }
        }
        let mut warnings = Vec::new();
        if let Some(skipped) = payload_obj.get("skipped").and_then(Value::as_array) {
            metadata.insert("skipped".to_string(), Value::Array(skipped.clone()));
            for entry in skipped {
                let key = entry.get("key").and_then(Value::as_str).unwrap_or("?");
                let status = entry
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("skipped");
                warnings.push(format!("{key}: {status}"));
            }
        }
        let mut done = Map::new();
        done.insert("count".to_string(), Value::from(count));
        if let Some(value) = payload_obj.get("ready_count") {
            done.insert("ready_count".to_string(), value.clone());
        }
        ctx.emit("export", EVENT_STATE_DONE, done);

        if count == 0 {
            let error = ErrorInfo::new("provider_error", "export-paperforge produced no items")
                .with_stage("export");
            return Ok(ctx.finish(
                STATUS_FAILED,
                artifacts,
                Map::new(),
                warnings,
                Some(error),
                metadata,
            ));
        }
        Ok(ctx.finish_ok(artifacts, Map::new(), warnings, metadata))
    }

    fn run_doctor(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, &[], "fetch.doctor")?;
        ctx.check_cancelled()?;
        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("fetch.doctor".to_string()),
        );
        ctx.emit("doctor", EVENT_STATE_STARTED, started);
        let mut command = self.command.command();
        command.arg("doctor").arg("--json");
        let (output, stdout) = run_capture(&mut command, ctx.cancel.clone(), ctx.timeout, &[])?;
        if output.cancelled {
            return Err(SdkError::Cancelled("fetch.doctor cancelled".to_string()));
        }
        if output.timed_out {
            return Err(SdkError::Timeout("fetch.doctor timed out".to_string()));
        }
        let parsed: Option<Value> = serde_json::from_str(stdout.trim()).ok();
        let Some(report) = parsed else {
            if output.returncode != Some(0) {
                return Err(process_failure("fetch.doctor", output));
            }
            return Err(SdkError::internal("fetch.doctor returned invalid JSON"));
        };
        let report_obj = report
            .as_object()
            .ok_or_else(|| SdkError::internal("fetch.doctor response must be a JSON object"))?;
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
            Ok(ctx.finish_ok(Vec::new(), Map::new(), Vec::new(), report_obj.clone()))
        } else {
            let error = ErrorInfo::new(
                "config_error",
                "paperforge-fetch doctor reported failing checks",
            )
            .with_stage("doctor")
            .with_details(report_obj.clone());
            Ok(ctx.finish(
                STATUS_FAILED,
                Vec::new(),
                Map::new(),
                Vec::new(),
                Some(error),
                report_obj.clone(),
            ))
        }
    }
}

impl Adapter for FetchAdapter {
    fn capability(&self) -> ToolCapability {
        probe_tool("fetch", &self.command, FETCH_OPERATIONS)
    }

    fn run(&self, request: &ToolRequest, ctx: &mut RunContext<'_>) -> Result<RunResult, SdkError> {
        match request.operation.as_str() {
            "fetch.search" => self.run_search(request, ctx),
            "fetch.fetch" => self.run_fetch(request, ctx),
            "fetch.render_pdf" => self.run_render_pdf(request, ctx),
            "fetch.export_paperforge" => self.run_export_paperforge(request, ctx),
            "fetch.doctor" => self.run_doctor(request, ctx),
            other => Err(SdkError::invalid(format!(
                "unsupported operation `{other}` for fetch"
            ))),
        }
    }
}

fn check_process(operation: &str, output: ProcessOutput) -> Result<(), SdkError> {
    if output.cancelled {
        return Err(SdkError::Cancelled(format!("{operation} cancelled")));
    }
    if output.timed_out {
        return Err(SdkError::Timeout(format!("{operation} timed out")));
    }
    if output.returncode != Some(0) {
        return Err(process_failure(operation, output));
    }
    Ok(())
}

fn fetch_label(result: &Value) -> String {
    for key in ["doi", "pmid", "pmcid", "arxiv_id", "input"] {
        if let Some(value) = result.get(key).and_then(Value::as_str) {
            if !value.is_empty() {
                return value.to_string();
            }
        }
    }
    "paper".to_string()
}

fn fetch_failure_error(result: &Value, status: &str) -> ErrorInfo {
    let code = match status {
        "NOT_ENTITLED" => "not_entitled",
        "NEEDS_LOGIN" | "MANUAL_REQUIRED" | "MANUAL_TIMEOUT" | "CHALLENGE" => "manual_required",
        "NO_OA_VERSION" => "no_oa_version",
        "BLOCKED_BY_HOST" => "blocked_by_host",
        "RATE_LIMITED" => "rate_limited",
        "TIMEOUT" => "timeout",
        "NETWORK_ERROR" => "network_error",
        "VERIFY_REJECTED" => "verification_failed",
        "UNSUPPORTED" => "unsupported",
        _ => "provider_error",
    };
    let retryable = matches!(
        code,
        "blocked_by_host" | "rate_limited" | "timeout" | "network_error"
    );
    let message = result
        .get("message")
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("fetch failed with status {status}"));
    let mut details = Map::new();
    for key in [
        "doi",
        "pmid",
        "pmcid",
        "arxiv_id",
        "input",
        "status",
        "source",
        "next_action",
        "manual_action",
        "manual_download",
        "telemetry",
        "source_failures",
        "attempts",
        "agent_hint",
    ] {
        if let Some(value) = result.get(key) {
            details.insert(key.to_string(), value.clone());
        }
    }
    let mut error = ErrorInfo::new(code, message)
        .with_stage("fetch")
        .with_retryable(retryable)
        .with_details(details);
    if let Some(remediation) = result
        .get("manual_download")
        .and_then(|guide| guide.get("summary"))
        .and_then(Value::as_str)
    {
        error = error.with_remediation(remediation);
    }
    error
}

fn file_media_type_for_format(format: &str) -> (&'static str, &'static str) {
    match format.to_ascii_lowercase().as_str() {
        "pdf" => ("source_pdf", "application/pdf"),
        "jats_xml" | "xml" => ("source_document", "application/xml"),
        "html" => ("source_document", "text/html"),
        _ => ("source_document", "application/octet-stream"),
    }
}

fn artifact_with_hint(
    role: &str,
    path: &Path,
    media_type: &str,
    raw: Option<&Map<String, Value>>,
    metadata: Map<String, Value>,
) -> Result<Option<Artifact>, SdkError> {
    if !path.is_file() {
        return Ok(None);
    }
    let raw_bytes = raw
        .and_then(|object| object.get("bytes"))
        .and_then(Value::as_u64);
    let raw_sha = raw
        .and_then(|object| object.get("sha256"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    if raw_bytes.is_some() || raw_sha.is_some() {
        let metadata_fs = fs::metadata(path)?;
        Ok(Some(Artifact {
            role: role.to_string(),
            path: absolute_path(path)?,
            media_type: media_type.to_string(),
            bytes: Some(raw_bytes.unwrap_or(metadata_fs.len())),
            sha256: raw_sha.or_else(|| crate::artifacts::sha256_file(path).ok()),
            metadata,
        }))
    } else {
        Ok(Some(artifact_for_file(role, path, media_type, metadata)?))
    }
}

fn push_unique(
    artifacts: &mut Vec<Artifact>,
    seen: &mut HashSet<(String, String)>,
    artifact: Option<Artifact>,
) {
    if let Some(artifact) = artifact {
        let key = (
            artifact.role.clone(),
            artifact.path.to_string_lossy().into_owned(),
        );
        if seen.insert(key) {
            artifacts.push(artifact);
        }
    }
}

fn push_existing_artifact(
    artifacts: &mut Vec<Artifact>,
    seen: &mut HashSet<(String, String)>,
    role: &str,
    path: &Path,
    media_type: &str,
    metadata: Map<String, Value>,
) -> Result<(), SdkError> {
    let artifact = artifact_with_hint(role, path, media_type, None, metadata)?;
    push_unique(artifacts, seen, artifact);
    Ok(())
}

fn push_fetch_result_artifacts(
    result: &Value,
    artifacts: &mut Vec<Artifact>,
    seen: &mut HashSet<(String, String)>,
) -> Result<(), SdkError> {
    let Some(object) = result.as_object() else {
        return Ok(());
    };
    if let Some(artifact_obj) = object.get("artifact").and_then(Value::as_object) {
        if let Some(path) = artifact_obj.get("path").and_then(Value::as_str) {
            let format = artifact_obj
                .get("format")
                .and_then(Value::as_str)
                .unwrap_or("pdf");
            let (role, media_type) = file_media_type_for_format(format);
            let mut metadata = Map::new();
            for key in ["format", "source", "verification"] {
                if let Some(value) = artifact_obj.get(key) {
                    metadata.insert(key.to_string(), value.clone());
                }
            }
            let artifact = artifact_with_hint(
                role,
                &PathBuf::from(path),
                media_type,
                Some(artifact_obj),
                metadata,
            )?;
            push_unique(artifacts, seen, artifact);
        }
    }
    if let Some(fmt) = object.get("format_info").and_then(Value::as_object) {
        for (key, role, media_type) in [
            ("synthesized_pdf_path", "generated_pdf", "application/pdf"),
            ("canonical_json_path", "canonical_json", "application/json"),
            ("fulltext_md_path", "markdown", "text/markdown"),
        ] {
            if let Some(path) = fmt.get(key).and_then(Value::as_str) {
                let artifact =
                    artifact_with_hint(role, &PathBuf::from(path), media_type, None, Map::new())?;
                push_unique(artifacts, seen, artifact);
            }
        }
        if let Some(paths) = fmt.get("si_paths").and_then(Value::as_array) {
            for path in paths.iter().filter_map(Value::as_str) {
                let artifact = artifact_with_hint(
                    "supplementary",
                    &PathBuf::from(path),
                    "application/octet-stream",
                    None,
                    Map::new(),
                )?;
                push_unique(artifacts, seen, artifact);
            }
        }
    }
    Ok(())
}

fn push_export_item_artifacts(
    item: &Map<String, Value>,
    artifacts: &mut Vec<Artifact>,
    seen: &mut HashSet<(String, String)>,
) -> Result<(), SdkError> {
    let mut base_meta = Map::new();
    for key in ["key", "doi", "pmid", "pmcid", "arxiv_id", "title", "year"] {
        if let Some(value) = item.get(key) {
            base_meta.insert(key.to_string(), value.clone());
        }
    }
    if let Some(path) = item.get("original_path").and_then(Value::as_str) {
        let artifact = artifact_with_hint(
            "source_document",
            &PathBuf::from(path),
            "application/octet-stream",
            Some(item),
            base_meta.clone(),
        )?;
        push_unique(artifacts, seen, artifact);
    }
    if let Some(path) = item.get("pdf_path").and_then(Value::as_str) {
        let origin = item.get("pdf_origin").and_then(Value::as_str).unwrap_or("");
        let role = if origin.contains("synthesized") {
            "generated_pdf"
        } else {
            "source_pdf"
        };
        let mut meta = base_meta.clone();
        if let Some(value) = item.get("pdf_origin") {
            meta.insert("pdf_origin".to_string(), value.clone());
        }
        if let Some(value) = item.get("pdf_engine") {
            meta.insert("pdf_engine".to_string(), value.clone());
        }
        let mut raw = item.clone();
        if let Some(sha) = item.get("pdf_sha256") {
            raw.insert("sha256".to_string(), sha.clone());
        }
        let artifact = artifact_with_hint(
            role,
            &PathBuf::from(path),
            "application/pdf",
            Some(&raw),
            meta,
        )?;
        push_unique(artifacts, seen, artifact);
    }
    for (key, role, media_type) in [
        ("canonical_json_path", "canonical_json", "application/json"),
        ("fulltext_md_path", "markdown", "text/markdown"),
        (
            "blocks_raw_jsonl_path",
            "ocr_payload",
            "application/x-ndjson",
        ),
    ] {
        if let Some(path) = item.get(key).and_then(Value::as_str) {
            let artifact = artifact_with_hint(
                role,
                &PathBuf::from(path),
                media_type,
                None,
                base_meta.clone(),
            )?;
            push_unique(artifacts, seen, artifact);
        }
    }
    if let Some(paths) = item.get("supplementary_files").and_then(Value::as_array) {
        for path in paths.iter().filter_map(Value::as_str) {
            let artifact = artifact_with_hint(
                "supplementary",
                &PathBuf::from(path),
                "application/octet-stream",
                None,
                base_meta.clone(),
            )?;
            push_unique(artifacts, seen, artifact);
        }
    }
    Ok(())
}

fn render_artifact(path: &Path, payload: &Map<String, Value>) -> Result<Artifact, SdkError> {
    let mut metadata = Map::new();
    for key in ["filename", "engine", "verification"] {
        if let Some(value) = payload.get(key) {
            metadata.insert(key.to_string(), value.clone());
        }
    }
    let raw_sha = payload
        .get("sha256")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let raw_bytes = payload.get("bytes").and_then(Value::as_u64);
    if raw_sha.is_some() || raw_bytes.is_some() {
        let metadata_fs = fs::metadata(path)?;
        Ok(Artifact {
            role: "generated_pdf".to_string(),
            path: absolute_path(path)?,
            media_type: "application/pdf".to_string(),
            bytes: Some(raw_bytes.unwrap_or(metadata_fs.len())),
            sha256: raw_sha.or_else(|| crate::artifacts::sha256_file(path).ok()),
            metadata,
        })
    } else {
        artifact_for_file("generated_pdf", path, "application/pdf", metadata)
    }
}

#[cfg(test)]
mod tests {
    use super::fetch_failure_error;
    use serde_json::json;

    #[test]
    fn maps_all_fetch_failure_statuses() {
        let cases = [
            ("NOT_ENTITLED", "not_entitled", false),
            ("NEEDS_LOGIN", "manual_required", false),
            ("MANUAL_REQUIRED", "manual_required", false),
            ("MANUAL_TIMEOUT", "manual_required", false),
            ("CHALLENGE", "manual_required", false),
            ("NO_OA_VERSION", "no_oa_version", false),
            ("BLOCKED_BY_HOST", "blocked_by_host", true),
            ("RATE_LIMITED", "rate_limited", true),
            ("TIMEOUT", "timeout", true),
            ("NETWORK_ERROR", "network_error", true),
            ("VERIFY_REJECTED", "verification_failed", false),
            ("UNSUPPORTED", "unsupported", false),
            ("SOMETHING_NEW", "provider_error", false),
        ];
        for (status, expected_code, retryable) in cases {
            let result = json!({
                "doi": "10.1000/test",
                "status": status,
                "message": "failed",
                "manual_download": {"reason_kind": "login_required"},
                "telemetry": {"latency_ms": 12},
            });
            let error = fetch_failure_error(&result, status);
            assert_eq!(error.code, expected_code, "status {status}");
            assert_eq!(error.retryable, retryable, "status {status}");
            assert_eq!(error.details["doi"], json!("10.1000/test"));
            assert_eq!(
                error.details["manual_download"]["reason_kind"],
                json!("login_required")
            );
            assert_eq!(error.details["telemetry"]["latency_ms"], json!(12));
        }
    }
}
