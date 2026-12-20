//! PaperForge-fetch adapter. Invokes the existing `paperforge-fetch` Rust CLI.

use serde_json::{Map, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use super::{probe_help_text, probe_tool, process_failure, ToolAdapter};
use crate::artifacts::{
    absolute_path, artifact_for_dir, artifact_for_existing_with_mode, artifact_for_file_with_mode,
    ArtifactHashMode,
};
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
use crate::process::{
    run_capture, run_capture_in_dir, run_process_in_dir, ProcessOutput, ToolCommand,
};

const FETCH_OPERATIONS: &[&str] = &[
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
    "no_config",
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
    "no_config",
];
const FETCH_BATCH_OPTIONS: &[&str] = &[
    "resume",
    "job_id",
    "name",
    "report_dir",
    "browser",
    "interactive",
    "institution",
    "ensure_pdf",
    "use_daemon",
    "daemon_addr",
    "no_config",
];
const FETCH_RENDER_OPTIONS: &[&str] = &["out", "browser_pdf", "no_config"];
const FETCH_EXPORT_OPTIONS: &[&str] = &["job_id", "no_copy", "no_md", "browser_pdf", "no_config"];
const FETCH_DOCTOR_OPTIONS: &[&str] = &["no_config"];
const FETCH_JOBS_OPTIONS: &[&str] = &["action", "job_id", "use_daemon", "daemon_addr", "no_config"];
const FETCH_SESSIONS_OPTIONS: &[&str] = &["local", "daemon_addr", "no_config"];
const FETCH_UNLOCK_OPTIONS: &[&str] = &[
    "action_id",
    "doi",
    "url",
    "channel",
    "timeout_secs",
    "use_daemon",
    "daemon_addr",
    "no_config",
];
const FETCH_SCHOOLS_OPTIONS: &[&str] = &["query", "no_config"];
const FETCH_EXPORT_CITATIONS_OPTIONS: &[&str] = &["job_id", "format", "out", "no_config"];

const SUCCESS_STATUSES: &[&str] = &[
    "FOUND_LOCAL",
    "FETCHED_OA",
    "FETCHED_TDM",
    "FETCHED_INSTITUTION",
    "FETCHED_BROWSER",
];

pub(crate) struct FetchAdapter {
    command: ToolCommand,
    cancel_stdin_supported: OnceLock<bool>,
    no_config_supported: OnceLock<bool>,
    schools_subcommand_supported: OnceLock<bool>,
}

impl FetchAdapter {
    pub(crate) fn new(command: ToolCommand) -> Self {
        Self {
            command,
            cancel_stdin_supported: OnceLock::new(),
            no_config_supported: OnceLock::new(),
            schools_subcommand_supported: OnceLock::new(),
        }
    }

    fn supports_cancel_stdin(&self) -> bool {
        *self
            .cancel_stdin_supported
            .get_or_init(|| probe_help_text(&self.command, "fetch").contains("--cancel-stdin"))
    }

    fn supports_no_config(&self) -> bool {
        *self
            .no_config_supported
            .get_or_init(|| probe_root_help_text(&self.command).contains("--no-config"))
    }

    fn supports_schools_subcommand(&self) -> bool {
        *self.schools_subcommand_supported.get_or_init(|| {
            let mut process = self.command.command();
            process.arg("schools").arg("--help");
            match run_capture(&mut process, None, Some(Duration::from_secs(5)), &[]) {
                Ok((output, stdout)) => {
                    output.returncode == Some(0)
                        && format!("{stdout}\n{}", output.stderr)
                            .to_ascii_lowercase()
                            .contains("--json")
                }
                Err(_) => false,
            }
        })
    }

    fn build_command(
        &self,
        options: &Map<String, Value>,
    ) -> Result<std::process::Command, SdkError> {
        let mut command = self.command.command();
        if opt_bool(options, "no_config")?.unwrap_or(false) && self.supports_no_config() {
            command.arg("--no-config");
        }
        Ok(command)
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

        let supports_cancel_stdin = self.supports_cancel_stdin();
        let mut command = self.build_command(&request.options)?;
        command.arg("search").arg(&query).arg("--json");
        if supports_cancel_stdin {
            command.arg("--cancel-stdin");
        }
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

        let (output, stdout) = run_capture_with_cancel_stdin(
            &mut command,
            ctx.cancel.clone(),
            ctx.timeout,
            supports_cancel_stdin,
            &ctx.envs,
            ctx.cwd.as_deref(),
        )?;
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
            artifacts.push(artifact_for_file_with_mode(
                "search_results_json",
                &path,
                "application/json",
                Map::new(),
                ctx.hash_mode,
            )?);
        }
        if let Some(path) = out_path.as_deref() {
            if let Some(artifact) = artifact_for_existing_with_mode(
                "identifier_queue",
                path,
                "text/plain",
                ctx.hash_mode,
            )? {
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

        let supports_cancel_stdin = self.supports_cancel_stdin();
        let mut command = self.build_command(&request.options)?;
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
        if supports_cancel_stdin {
            command.arg("--cancel-stdin");
        }
        command.arg("--jsonl");

        let mut results: Vec<Value> = Vec::new();
        let mut parse_warnings: Vec<String> = Vec::new();
        let cancel = ctx.cancel.clone();
        let timeout = ctx.timeout;
        let envs = ctx.envs.clone();
        let cwd = ctx.cwd.clone();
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

        finalize_paper_results(ctx, "fetch", request, results, parse_warnings, Map::new())
    }

    fn run_batch(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, FETCH_BATCH_OPTIONS, "fetch.batch")?;
        let input_file = input_path(&request.input, &["path", "file", "input"])?;
        let resume = match opt_string(&request.options, "resume")? {
            Some(value) if !value.trim().is_empty() => Some(value),
            _ => input_string(&request.input, "resume")?.filter(|value| !value.trim().is_empty()),
        };
        if input_file.is_none() && resume.is_none() {
            return Err(SdkError::invalid(
                "fetch.batch requires input.path or option `resume`",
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
        let job_id = opt_string(&request.options, "job_id")?;
        let name = opt_string(&request.options, "name")?;
        let report_dir = opt_string(&request.options, "report_dir")?;

        ctx.check_cancelled()?;
        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("fetch.batch".to_string()),
        );
        if let Some(path) = input_file.as_deref() {
            started.insert(
                "file".to_string(),
                Value::String(path.to_string_lossy().into_owned()),
            );
        }
        if let Some(resume_id) = resume.as_deref() {
            started.insert("resume".to_string(), Value::String(resume_id.to_string()));
        }
        if let Some(job) = job_id.as_deref() {
            started.insert("job_id".to_string(), Value::String(job.to_string()));
        }
        ctx.emit("batch", EVENT_STATE_STARTED, started);

        let supports_cancel_stdin = self.supports_cancel_stdin();
        let mut command = self.build_command(&request.options)?;
        command.arg("batch");
        if let Some(path) = input_file.as_deref() {
            command.arg(path);
        }
        if let Some(resume_id) = resume.as_deref() {
            command.arg("--resume").arg(resume_id);
        }
        if let Some(job) = job_id.as_deref() {
            command.arg("--job-id").arg(job);
        }
        if let Some(batch_name) = name.as_deref() {
            command.arg("--name").arg(batch_name);
        }
        if let Some(output_dir) = request.output_dir.as_deref() {
            fs::create_dir_all(output_dir)?;
            command.arg("--output-dir").arg(output_dir);
        }
        if let Some(rdir) = report_dir.as_deref() {
            command.arg("--report-dir").arg(rdir);
        }
        if opt_bool(&request.options, "browser")?.unwrap_or(false) {
            command.arg("--browser");
        }
        if opt_bool(&request.options, "interactive")?.unwrap_or(false) {
            command.arg("--interactive");
        }
        if opt_bool(&request.options, "institution")?.unwrap_or(false) {
            command.arg("--institution");
        }
        if opt_bool(&request.options, "ensure_pdf")?.unwrap_or(false) {
            command.arg("--ensure-pdf");
        }
        if opt_bool(&request.options, "use_daemon")?.unwrap_or(false) {
            command.arg("--use-daemon");
        }
        if let Some(addr) = opt_string(&request.options, "daemon_addr")? {
            command.arg("--daemon-addr").arg(addr);
        }
        if supports_cancel_stdin {
            command.arg("--cancel-stdin");
        }
        command.arg("--jsonl");

        let mut results: Vec<Value> = Vec::new();
        let mut parse_warnings: Vec<String> = Vec::new();
        let cancel = ctx.cancel.clone();
        let timeout = ctx.timeout;
        let envs = ctx.envs.clone();
        let cwd = ctx.cwd.clone();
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
                        emitter.emit("batch", EVENT_STATE_PROGRESS, payload);
                    }
                    Err(_) => parse_warnings.push(format!("unparsed batch output line: {trimmed}")),
                }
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
        check_process("fetch.batch", output)?;

        let mut extra_metadata = Map::new();
        if let Some(job) = job_id {
            extra_metadata.insert("job_id".to_string(), Value::String(job));
        }
        if let Some(resume_id) = resume {
            extra_metadata.insert("resume".to_string(), Value::String(resume_id));
        }
        if let Some(batch_name) = name {
            extra_metadata.insert("name".to_string(), Value::String(batch_name));
        }
        if let Some(rdir) = report_dir {
            extra_metadata.insert("report_dir".to_string(), Value::String(rdir));
        }
        finalize_paper_results(
            ctx,
            "batch",
            request,
            results,
            parse_warnings,
            extra_metadata,
        )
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

        let supports_cancel_stdin = self.supports_cancel_stdin();
        let mut command = self.build_command(&request.options)?;
        command.arg("render-pdf").arg(&target).arg("--json");
        if supports_cancel_stdin {
            command.arg("--cancel-stdin");
        }
        if let Some(path) = out_path.as_deref() {
            command.arg("--out").arg(path);
        }
        if opt_bool(&request.options, "browser_pdf")?.unwrap_or(false) {
            command.arg("--browser-pdf");
        }
        let (output, stdout) = run_capture_with_cancel_stdin(
            &mut command,
            ctx.cancel.clone(),
            ctx.timeout,
            supports_cancel_stdin,
            &ctx.envs,
            ctx.cwd.as_deref(),
        )?;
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
        let artifact = render_artifact(&rendered_path, payload_obj, ctx.hash_mode)?;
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

        let supports_cancel_stdin = self.supports_cancel_stdin();
        let mut command = self.build_command(&request.options)?;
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
        if supports_cancel_stdin {
            command.arg("--cancel-stdin");
        }
        command.arg("--json");

        let (output, stdout) = run_capture_with_cancel_stdin(
            &mut command,
            ctx.cancel.clone(),
            ctx.timeout,
            supports_cancel_stdin,
            &ctx.envs,
            ctx.cwd.as_deref(),
        )?;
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
                    ctx.hash_mode,
                )?;
            }
        }
        if let Some(items) = payload_obj.get("items").and_then(Value::as_array) {
            for item in items {
                if let Some(object) = item.as_object() {
                    push_export_item_artifacts(object, &mut artifacts, &mut seen, ctx.hash_mode)?;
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
        reject_unknown(&request.options, FETCH_DOCTOR_OPTIONS, "fetch.doctor")?;
        ctx.check_cancelled()?;
        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("fetch.doctor".to_string()),
        );
        ctx.emit("doctor", EVENT_STATE_STARTED, started);
        let mut command = self.build_command(&request.options)?;
        command.arg("doctor").arg("--json");
        let (output, stdout) = run_capture_in_dir(
            &mut command,
            ctx.cancel.clone(),
            ctx.timeout,
            &ctx.envs,
            ctx.cwd.as_deref(),
        )?;
        if output.cancelled || output.returncode == Some(130) {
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

    fn run_jobs(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, FETCH_JOBS_OPTIONS, "fetch.jobs")?;
        let raw_action = match opt_string(&request.options, "action")? {
            Some(value) if !value.trim().is_empty() => value,
            _ => input_string(&request.input, "action")?
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "list".to_string()),
        };
        let action = match raw_action.trim().to_ascii_lowercase().as_str() {
            "list" => "list",
            "status" => "status",
            "pause" => "pause",
            "resume" => "resume",
            "cancel" => "cancel",
            "retry-failed" | "retry_failed" => "retry-failed",
            other => {
                return Err(SdkError::invalid(format!(
                    "unknown fetch.jobs action `{other}` (expected list, status, pause, resume, cancel, retry-failed)"
                )));
            }
        };
        let job_id = match opt_string(&request.options, "job_id")? {
            Some(value) if !value.trim().is_empty() => Some(value),
            _ => input_string(&request.input, "job_id")?.filter(|value| !value.trim().is_empty()),
        };
        if action != "list" && job_id.is_none() {
            return Err(SdkError::invalid(format!(
                "fetch.jobs `{action}` requires job_id"
            )));
        }

        ctx.check_cancelled()?;
        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("fetch.jobs".to_string()),
        );
        started.insert("action".to_string(), Value::String(action.to_string()));
        if let Some(job) = job_id.as_deref() {
            started.insert("job_id".to_string(), Value::String(job.to_string()));
        }
        ctx.emit("jobs", EVENT_STATE_STARTED, started);

        let mut command = self.build_command(&request.options)?;
        command.arg("jobs").arg(action);
        if let Some(job) = job_id.as_deref() {
            command.arg("--job-id").arg(job);
        }
        if opt_bool(&request.options, "use_daemon")?.unwrap_or(false) {
            command.arg("--use-daemon");
        }
        if let Some(addr) = opt_string(&request.options, "daemon_addr")? {
            command.arg("--daemon-addr").arg(addr);
        }
        command.arg("--json");

        let (output, stdout) = run_capture_in_dir(
            &mut command,
            ctx.cancel.clone(),
            ctx.timeout,
            &ctx.envs,
            ctx.cwd.as_deref(),
        )?;
        check_process("fetch.jobs", output)?;
        let payload: Value = serde_json::from_str(stdout.trim()).map_err(|error| {
            SdkError::internal(format!("fetch.jobs returned invalid JSON: {error}"))
        })?;

        let mut metadata = Map::new();
        metadata.insert("action".to_string(), Value::String(action.to_string()));
        let mut done = Map::new();
        done.insert("action".to_string(), Value::String(action.to_string()));
        match payload {
            Value::Array(items) => {
                let count = items.len() as u64;
                metadata.insert("jobs".to_string(), Value::Array(items));
                metadata.insert("count".to_string(), Value::from(count));
                done.insert("count".to_string(), Value::from(count));
            }
            Value::Object(obj) => {
                for (key, value) in obj {
                    metadata.insert(key, value);
                }
                if let Some(jobs) = metadata.get("jobs").and_then(Value::as_array) {
                    let count = jobs.len() as u64;
                    metadata
                        .entry("count".to_string())
                        .or_insert_with(|| Value::from(count));
                    done.insert("count".to_string(), Value::from(count));
                }
                if let Some(job) = metadata.get("job_id") {
                    done.insert("job_id".to_string(), job.clone());
                }
                if let Some(state) = metadata.get("state") {
                    done.insert("state".to_string(), state.clone());
                }
            }
            _ => {
                return Err(SdkError::internal(
                    "fetch.jobs response must be a JSON object or array",
                ));
            }
        }
        ctx.emit("jobs", EVENT_STATE_DONE, done);
        Ok(ctx.finish_ok(Vec::new(), Map::new(), Vec::new(), metadata))
    }

    fn run_sessions(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, FETCH_SESSIONS_OPTIONS, "fetch.sessions")?;
        let local = opt_bool(&request.options, "local")?.unwrap_or(false);

        ctx.check_cancelled()?;
        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("fetch.sessions".to_string()),
        );
        started.insert("local".to_string(), Value::Bool(local));
        ctx.emit("sessions", EVENT_STATE_STARTED, started);

        let mut command = self.build_command(&request.options)?;
        command.arg("sessions");
        if local {
            command.arg("--local");
        }
        if let Some(addr) = opt_string(&request.options, "daemon_addr")? {
            command.arg("--daemon-addr").arg(addr);
        }
        command.arg("--json");

        let (output, stdout) = run_capture_in_dir(
            &mut command,
            ctx.cancel.clone(),
            ctx.timeout,
            &ctx.envs,
            ctx.cwd.as_deref(),
        )?;
        check_process("fetch.sessions", output)?;
        let payload: Value = serde_json::from_str(stdout.trim()).map_err(|error| {
            SdkError::internal(format!("fetch.sessions returned invalid JSON: {error}"))
        })?;
        let payload_obj = payload
            .as_object()
            .ok_or_else(|| SdkError::internal("fetch.sessions response must be a JSON object"))?
            .clone();

        let mut done = Map::new();
        done.insert("local".to_string(), Value::Bool(local));
        if let Some(entries) = payload_obj.get("entries").and_then(Value::as_array) {
            done.insert("entries".to_string(), Value::from(entries.len() as u64));
        }
        ctx.emit("sessions", EVENT_STATE_DONE, done);
        Ok(ctx.finish_ok(Vec::new(), Map::new(), Vec::new(), payload_obj))
    }

    fn run_unlock(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, FETCH_UNLOCK_OPTIONS, "fetch.unlock")?;
        let action_id = match opt_string(&request.options, "action_id")? {
            Some(value) if !value.trim().is_empty() => Some(value),
            _ => {
                input_string(&request.input, "action_id")?.filter(|value| !value.trim().is_empty())
            }
        };
        let doi = match opt_string(&request.options, "doi")? {
            Some(value) if !value.trim().is_empty() => Some(value),
            _ => input_string(&request.input, "doi")?.filter(|value| !value.trim().is_empty()),
        };
        let url = match opt_string(&request.options, "url")? {
            Some(value) if !value.trim().is_empty() => Some(value),
            _ => input_string(&request.input, "url")?.filter(|value| !value.trim().is_empty()),
        };
        let channel = match opt_string(&request.options, "channel")? {
            Some(value) if !value.trim().is_empty() => Some(value),
            _ => input_string(&request.input, "channel")?.filter(|value| !value.trim().is_empty()),
        };
        if action_id.is_none() && doi.is_none() && url.is_none() && channel.is_none() {
            return Err(SdkError::invalid(
                "fetch.unlock requires at least one of action_id, doi, url, or channel",
            ));
        }

        ctx.check_cancelled()?;
        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("fetch.unlock".to_string()),
        );
        if let Some(id) = action_id.as_deref() {
            started.insert("action_id".to_string(), Value::String(id.to_string()));
        }
        if let Some(d) = doi.as_deref() {
            started.insert("doi".to_string(), Value::String(d.to_string()));
        }
        if let Some(ch) = channel.as_deref() {
            started.insert("channel".to_string(), Value::String(ch.to_string()));
        }
        ctx.emit("unlock", EVENT_STATE_STARTED, started);

        let mut command = self.build_command(&request.options)?;
        command.arg("unlock");
        if let Some(id) = action_id.as_deref() {
            command.arg("--action-id").arg(id);
        }
        if let Some(d) = doi.as_deref() {
            command.arg("--doi").arg(d);
        }
        if let Some(target_url) = url.as_deref() {
            command.arg("--url").arg(target_url);
        }
        if let Some(ch) = channel.as_deref() {
            command.arg("--channel").arg(ch);
        }
        if let Some(secs) = opt_u64(&request.options, "timeout_secs")? {
            command.arg("--timeout-secs").arg(secs.to_string());
        }
        if opt_bool(&request.options, "use_daemon")?.unwrap_or(false) {
            command.arg("--use-daemon");
        }
        if let Some(addr) = opt_string(&request.options, "daemon_addr")? {
            command.arg("--daemon-addr").arg(addr);
        }
        command.arg("--json");

        let (output, stdout) = run_capture_in_dir(
            &mut command,
            ctx.cancel.clone(),
            ctx.timeout,
            &ctx.envs,
            ctx.cwd.as_deref(),
        )?;
        check_process("fetch.unlock", output)?;
        let payload: Value = serde_json::from_str(stdout.trim()).map_err(|error| {
            SdkError::internal(format!("fetch.unlock returned invalid JSON: {error}"))
        })?;
        let payload_obj = payload
            .as_object()
            .ok_or_else(|| SdkError::internal("fetch.unlock response must be a JSON object"))?
            .clone();

        let mut artifacts = Vec::new();
        let mut seen = HashSet::new();
        if let Some(result_val) = payload_obj.get("result") {
            push_fetch_result_artifacts(result_val, &mut artifacts, &mut seen, ctx.hash_mode)?;
        }

        let ok = payload_obj
            .get("ok")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let mut done = Map::new();
        done.insert("ok".to_string(), Value::Bool(ok));
        if let Some(ch) = payload_obj.get("channel") {
            done.insert("channel".to_string(), ch.clone());
        }
        if ok {
            ctx.emit("unlock", EVENT_STATE_DONE, done);
            Ok(ctx.finish_ok(artifacts, Map::new(), Vec::new(), payload_obj))
        } else {
            let error = if let Some(result_val) = payload_obj.get("result") {
                let status = result_val
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_uppercase();
                let mut err = fetch_failure_error(result_val, &status);
                err.stage = Some("unlock".to_string());
                err
            } else {
                let msg = payload_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("manual unlock did not complete")
                    .to_string();
                ErrorInfo::new("manual_required", msg)
                    .with_stage("unlock")
                    .with_details(payload_obj.clone())
            };
            ctx.emit("unlock", EVENT_STATE_FAILED, done);
            Ok(ctx.finish(
                STATUS_FAILED,
                artifacts,
                Map::new(),
                Vec::new(),
                Some(error),
                payload_obj,
            ))
        }
    }

    fn run_schools(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(&request.options, FETCH_SCHOOLS_OPTIONS, "fetch.schools")?;
        let query = match opt_string(&request.options, "query")? {
            Some(value) if !value.trim().is_empty() => Some(value),
            _ => input_string(&request.input, "query")?.filter(|value| !value.trim().is_empty()),
        };

        ctx.check_cancelled()?;
        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("fetch.schools".to_string()),
        );
        if let Some(q) = query.as_deref() {
            started.insert("query".to_string(), Value::String(q.to_string()));
        }
        ctx.emit("schools", EVENT_STATE_STARTED, started);

        let mut command = self.build_command(&request.options)?;
        if self.supports_schools_subcommand() {
            command.arg("schools");
            if let Some(q) = query.as_deref() {
                command.arg(q);
            }
            command.arg("--json");
        } else {
            command.arg("config").arg("schools");
            if let Some(q) = query.as_deref() {
                command.arg(q);
            }
        }

        let (output, stdout) = run_capture_in_dir(
            &mut command,
            ctx.cancel.clone(),
            ctx.timeout,
            &ctx.envs,
            ctx.cwd.as_deref(),
        )?;
        check_process("fetch.schools", output)?;
        let payload: Value = serde_json::from_str(stdout.trim()).map_err(|error| {
            SdkError::internal(format!("fetch.schools returned invalid JSON: {error}"))
        })?;

        let mut metadata = Map::new();
        let count: Option<u64>;
        match payload {
            Value::Array(items) => {
                count = Some(items.len() as u64);
                metadata.insert("schools".to_string(), Value::Array(items));
                metadata.insert("count".to_string(), Value::from(count.unwrap()));
            }
            Value::Object(obj) => {
                for (key, value) in obj {
                    metadata.insert(key, value);
                }
                if !metadata.contains_key("schools") {
                    if let Some(presets) = metadata.get("presets").cloned() {
                        metadata.insert("schools".to_string(), presets);
                    }
                }
                count = metadata.get("count").and_then(Value::as_u64).or_else(|| {
                    metadata
                        .get("schools")
                        .and_then(Value::as_array)
                        .map(|items| items.len() as u64)
                });
                if let Some(n) = count {
                    metadata
                        .entry("count".to_string())
                        .or_insert_with(|| Value::from(n));
                }
            }
            _ => {
                return Err(SdkError::internal(
                    "fetch.schools response must be a JSON array or object",
                ));
            }
        }
        if let Some(q) = query.as_deref() {
            metadata
                .entry("query".to_string())
                .or_insert_with(|| Value::String(q.to_string()));
        }

        let mut done = Map::new();
        if let Some(n) = count {
            done.insert("count".to_string(), Value::from(n));
        }
        if let Some(q) = query {
            done.insert("query".to_string(), Value::String(q));
        }
        ctx.emit("schools", EVENT_STATE_DONE, done);
        Ok(ctx.finish_ok(Vec::new(), Map::new(), Vec::new(), metadata))
    }

    fn run_export_citations(
        &self,
        request: &ToolRequest,
        ctx: &mut RunContext<'_>,
    ) -> Result<RunResult, SdkError> {
        reject_unknown(
            &request.options,
            FETCH_EXPORT_CITATIONS_OPTIONS,
            "fetch.export_citations",
        )?;
        let identifiers = input_string_list(&request.input, "identifiers")?.unwrap_or_default();
        let input_file = input_path(&request.input, &["path", "input"])?;
        if let Some(path) = input_file.as_deref() {
            if !path.is_file() {
                return Err(SdkError::not_found(format!(
                    "input file not found: {}",
                    path.display()
                )));
            }
        }
        let job_id = match opt_string(&request.options, "job_id")? {
            Some(value) if !value.trim().is_empty() => Some(value),
            _ => input_string(&request.input, "job_id")?.filter(|value| !value.trim().is_empty()),
        };
        if identifiers.is_empty() && input_file.is_none() && job_id.is_none() {
            return Err(SdkError::invalid(
                "fetch.export_citations requires identifiers, input.path, or job_id",
            ));
        }

        let raw_format =
            opt_string(&request.options, "format")?.unwrap_or_else(|| "bib".to_string());
        let (cli_format, extension, media_type) = normalize_citation_format(&raw_format)?;

        let mut out_path = opt_string(&request.options, "out")?.map(PathBuf::from);
        if out_path.is_none() {
            if let Some(output_dir) = request.output_dir.as_deref() {
                fs::create_dir_all(output_dir)?;
                out_path = Some(output_dir.join(format!("citations.{extension}")));
            }
        }
        if let Some(path) = out_path.as_deref() {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
        }

        ctx.check_cancelled()?;
        let mut started = Map::new();
        started.insert(
            "operation".to_string(),
            Value::String("fetch.export_citations".to_string()),
        );
        started.insert("format".to_string(), Value::String(cli_format.to_string()));
        ctx.emit("export_citations", EVENT_STATE_STARTED, started);

        let mut command = self.build_command(&request.options)?;
        command.arg("export-citations");
        for identifier in &identifiers {
            command.arg(identifier);
        }
        if let Some(path) = input_file.as_deref() {
            command.arg("--input").arg(path);
        }
        if let Some(job) = job_id.as_deref() {
            command.arg("--job-id").arg(job);
        }
        command.arg("--format").arg(cli_format);
        if let Some(path) = out_path.as_deref() {
            command.arg("--out").arg(path);
        }

        let (output, stdout) = run_capture_in_dir(
            &mut command,
            ctx.cancel.clone(),
            ctx.timeout,
            &ctx.envs,
            ctx.cwd.as_deref(),
        )?;
        check_process("fetch.export_citations", output)?;

        let mut artifacts = Vec::new();
        let mut metadata = Map::new();
        metadata.insert("format".to_string(), Value::String(cli_format.to_string()));
        let mut done = Map::new();
        done.insert("format".to_string(), Value::String(cli_format.to_string()));

        if let Some(path) = out_path.as_deref() {
            if !path.is_file() {
                return Err(SdkError::internal(format!(
                    "fetch.export_citations reported missing output: {}",
                    path.display()
                )));
            }
            let mut art_meta = Map::new();
            art_meta.insert("format".to_string(), Value::String(cli_format.to_string()));
            let artifact = artifact_for_file_with_mode(
                "citations",
                path,
                media_type,
                art_meta,
                ctx.hash_mode,
            )?;
            let abs = artifact.path.to_string_lossy().into_owned();
            metadata.insert("path".to_string(), Value::String(abs.clone()));
            done.insert("path".to_string(), Value::String(abs));
            artifacts.push(artifact);
        } else {
            let bytes = stdout.len() as u64;
            metadata.insert("content".to_string(), Value::String(stdout));
            done.insert("bytes".to_string(), Value::from(bytes));
        }

        ctx.emit("export_citations", EVENT_STATE_DONE, done);
        Ok(ctx.finish_ok(artifacts, Map::new(), Vec::new(), metadata))
    }
}

impl ToolAdapter for FetchAdapter {
    fn tool_name(&self) -> &str {
        "fetch"
    }

    fn capability(&self) -> ToolCapability {
        probe_tool("fetch", &self.command, FETCH_OPERATIONS)
    }

    fn run(&self, request: &ToolRequest, ctx: &mut RunContext<'_>) -> Result<RunResult, SdkError> {
        match request.operation.as_str() {
            "fetch.search" => self.run_search(request, ctx),
            "fetch.fetch" => self.run_fetch(request, ctx),
            "fetch.batch" => self.run_batch(request, ctx),
            "fetch.render_pdf" => self.run_render_pdf(request, ctx),
            "fetch.export_paperforge" => self.run_export_paperforge(request, ctx),
            "fetch.doctor" => self.run_doctor(request, ctx),
            "fetch.jobs" => self.run_jobs(request, ctx),
            "fetch.sessions" => self.run_sessions(request, ctx),
            "fetch.unlock" => self.run_unlock(request, ctx),
            "fetch.schools" => self.run_schools(request, ctx),
            "fetch.export_citations" => self.run_export_citations(request, ctx),
            other => Err(SdkError::invalid(format!(
                "unsupported operation `{other}` for fetch"
            ))),
        }
    }
}

fn probe_root_help_text(command: &ToolCommand) -> String {
    let mut process = command.command();
    process.arg("--help");
    match run_capture(&mut process, None, Some(Duration::from_secs(5)), &[]) {
        Ok((output, stdout)) => format!("{stdout}\n{}", output.stderr).to_ascii_lowercase(),
        Err(_) => String::new(),
    }
}

fn run_capture_with_cancel_stdin(
    command: &mut std::process::Command,
    cancel: Option<Arc<AtomicBool>>,
    timeout: Option<Duration>,
    cancel_stdin: bool,
    envs: &[(String, String)],
    cwd: Option<&Path>,
) -> Result<(ProcessOutput, String), SdkError> {
    let mut lines = Vec::new();
    let mut on_line = |line: &str| lines.push(line.to_string());
    let output = run_process_in_dir(
        command,
        cancel,
        timeout,
        cancel_stdin,
        envs,
        cwd,
        &mut on_line,
    )?;
    Ok((output, lines.join("\n")))
}

fn normalize_citation_format(
    raw: &str,
) -> Result<(&'static str, &'static str, &'static str), SdkError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "bib" | "bibtex" => Ok(("bib", "bib", "application/x-bibtex")),
        "ris" => Ok(("ris", "ris", "application/x-research-info-systems")),
        "csl" | "csl-json" | "csljson" | "json" => {
            Ok(("csl", "json", "application/vnd.citationstyles.csl+json"))
        }
        "enw" | "endnote" => Ok(("enw", "enw", "application/x-endnote-refer")),
        other => Err(SdkError::invalid(format!(
            "option `format` must be one of: bib, ris, csl, enw (got `{other}`)"
        ))),
    }
}

fn finalize_paper_results(
    ctx: &mut RunContext<'_>,
    stage: &str,
    request: &ToolRequest,
    results: Vec<Value>,
    parse_warnings: Vec<String>,
    mut extra_metadata: Map<String, Value>,
) -> Result<RunResult, SdkError> {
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
        push_fetch_result_artifacts(result, &mut artifacts, &mut seen, ctx.hash_mode)?;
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
    metadata.append(&mut extra_metadata);

    let mut done = Map::new();
    done.insert("total".to_string(), Value::from(total as u64));
    done.insert("succeeded".to_string(), Value::from(success_count as u64));
    done.insert("failed".to_string(), Value::from(failed_count as u64));

    if total == 0 {
        let error = ErrorInfo::new("provider_error", "paperforge-fetch returned no results")
            .with_stage(stage);
        ctx.emit(stage, EVENT_STATE_FAILED, done);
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
        ctx.emit(stage, EVENT_STATE_DONE, done);
        return Ok(ctx.finish_ok(artifacts, Map::new(), warnings, metadata));
    }
    if success_count > 0 {
        ctx.emit(stage, EVENT_STATE_DONE, done);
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
    let mut error = fetch_failure_error(first, status);
    error.stage = Some(stage.to_string());
    ctx.emit(stage, EVENT_STATE_FAILED, done);
    Ok(ctx.finish(
        STATUS_FAILED,
        artifacts,
        Map::new(),
        warnings,
        Some(error),
        metadata,
    ))
}

fn check_process(operation: &str, output: ProcessOutput) -> Result<(), SdkError> {
    if output.cancelled || output.returncode == Some(130) {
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
    hash_mode: ArtifactHashMode,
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
        let sha256 = match hash_mode {
            ArtifactHashMode::Always | ArtifactHashMode::MissingOnly => {
                raw_sha.or_else(|| crate::artifacts::sha256_file(path).ok())
            }
            ArtifactHashMode::Skip => raw_sha,
        };
        Ok(Some(Artifact {
            role: role.to_string(),
            path: absolute_path(path)?,
            media_type: media_type.to_string(),
            bytes: Some(raw_bytes.unwrap_or(metadata_fs.len())),
            sha256,
            metadata,
        }))
    } else {
        Ok(Some(artifact_for_file_with_mode(
            role, path, media_type, metadata, hash_mode,
        )?))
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
    hash_mode: ArtifactHashMode,
) -> Result<(), SdkError> {
    let artifact = artifact_with_hint(role, path, media_type, None, metadata, hash_mode)?;
    push_unique(artifacts, seen, artifact);
    Ok(())
}

fn push_fetch_result_artifacts(
    result: &Value,
    artifacts: &mut Vec<Artifact>,
    seen: &mut HashSet<(String, String)>,
    hash_mode: ArtifactHashMode,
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
                hash_mode,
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
                let artifact = artifact_with_hint(
                    role,
                    &PathBuf::from(path),
                    media_type,
                    None,
                    Map::new(),
                    hash_mode,
                )?;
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
                    hash_mode,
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
    hash_mode: ArtifactHashMode,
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
            hash_mode,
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
            hash_mode,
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
                hash_mode,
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
                hash_mode,
            )?;
            push_unique(artifacts, seen, artifact);
        }
    }
    Ok(())
}

fn render_artifact(
    path: &Path,
    payload: &Map<String, Value>,
    hash_mode: ArtifactHashMode,
) -> Result<Artifact, SdkError> {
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
        let sha256 = match hash_mode {
            ArtifactHashMode::Always | ArtifactHashMode::MissingOnly => {
                raw_sha.or_else(|| crate::artifacts::sha256_file(path).ok())
            }
            ArtifactHashMode::Skip => raw_sha,
        };
        Ok(Artifact {
            role: "generated_pdf".to_string(),
            path: absolute_path(path)?,
            media_type: "application/pdf".to_string(),
            bytes: Some(raw_bytes.unwrap_or(metadata_fs.len())),
            sha256,
            metadata,
        })
    } else {
        artifact_for_file_with_mode(
            "generated_pdf",
            path,
            "application/pdf",
            metadata,
            hash_mode,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{fetch_failure_error, normalize_citation_format};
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

    #[test]
    fn normalizes_citation_formats() {
        assert_eq!(
            normalize_citation_format("bib").unwrap(),
            ("bib", "bib", "application/x-bibtex")
        );
        assert_eq!(
            normalize_citation_format("bibtex").unwrap(),
            ("bib", "bib", "application/x-bibtex")
        );
        assert_eq!(
            normalize_citation_format("ris").unwrap(),
            ("ris", "ris", "application/x-research-info-systems")
        );
        assert_eq!(
            normalize_citation_format("csl-json").unwrap(),
            ("csl", "json", "application/vnd.citationstyles.csl+json")
        );
        assert_eq!(
            normalize_citation_format("endnote").unwrap(),
            ("enw", "enw", "application/x-endnote-refer")
        );
        assert!(normalize_citation_format("yaml").is_err());
    }
}
