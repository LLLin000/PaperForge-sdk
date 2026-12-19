//! Unified PaperForge client: capability discovery, dispatch, events, and error envelopes.

use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::adapters::fetch::FetchAdapter;
use crate::adapters::ocr::OcrAdapter;
use crate::adapters::trans::TransAdapter;
use crate::adapters::{resolve_command, Adapter};
use crate::context::RunContext;
use crate::error::SdkError;
use crate::events::EventEmitter;
use crate::models::{
    ErrorInfo, Event, RunResult, ToolCapability, ToolRequest, EVENT_STATE_CANCELLED,
    EVENT_STATE_DONE, EVENT_STATE_FAILED, PROTOCOL_VERSION, STATUS_CANCELLED, STATUS_FAILED,
    STATUS_PARTIAL, STATUS_SUCCEEDED,
};
use crate::process::ToolCommand;

static JOB_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Optional overrides for tool executables. Defaults resolve PATH and env vars.
#[derive(Debug, Clone, Default)]
pub struct ClientConfig {
    pub ocr_command: Option<ToolCommand>,
    pub trans_command: Option<ToolCommand>,
    pub fetch_command: Option<ToolCommand>,
}

impl ClientConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_ocr_command(mut self, command: ToolCommand) -> Self {
        self.ocr_command = Some(command);
        self
    }

    pub fn with_trans_command(mut self, command: ToolCommand) -> Self {
        self.trans_command = Some(command);
        self
    }

    pub fn with_fetch_command(mut self, command: ToolCommand) -> Self {
        self.fetch_command = Some(command);
        self
    }

    pub fn with_ocr_binary(mut self, path: impl Into<PathBuf>) -> Self {
        self.ocr_command = Some(ToolCommand::new(path));
        self
    }

    pub fn with_trans_binary(mut self, path: impl Into<PathBuf>) -> Self {
        self.trans_command = Some(ToolCommand::new(path));
        self
    }

    pub fn with_fetch_binary(mut self, path: impl Into<PathBuf>) -> Self {
        self.fetch_command = Some(ToolCommand::new(path));
        self
    }
}

/// Per-run options: event callback/file, cancellation flag, and overall timeout.
#[derive(Default)]
pub struct RunOptions<'a> {
    pub on_event: Option<&'a mut dyn FnMut(&Event)>,
    pub event_file: Option<PathBuf>,
    pub cancel: Option<Arc<AtomicBool>>,
    pub timeout: Option<Duration>,
}

impl<'a> RunOptions<'a> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn on_event(mut self, callback: &'a mut dyn FnMut(&Event)) -> Self {
        self.on_event = Some(callback);
        self
    }

    pub fn event_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.event_file = Some(path.into());
        self
    }

    pub fn cancel(mut self, flag: Arc<AtomicBool>) -> Self {
        self.cancel = Some(flag);
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

pub struct PaperForgeClient {
    ocr: OcrAdapter,
    trans: TransAdapter,
    fetch: FetchAdapter,
    capabilities: OnceLock<BTreeMap<String, ToolCapability>>,
}

impl Default for PaperForgeClient {
    fn default() -> Self {
        Self::new()
    }
}

impl PaperForgeClient {
    pub fn new() -> Self {
        Self::with_config(ClientConfig::default())
    }

    pub fn with_config(config: ClientConfig) -> Self {
        let ocr = OcrAdapter::new(resolve_command(
            config.ocr_command,
            "PAPERFORGE_OCR_BIN",
            "paperforge-ocr",
        ));
        let trans = TransAdapter::new(resolve_command(
            config.trans_command,
            "PAPERFORGE_TRANS_BIN",
            "paperforge-trans",
        ));
        let fetch = FetchAdapter::new(resolve_command(
            config.fetch_command,
            "PAPERFORGE_FETCH_BIN",
            "paperforge-fetch",
        ));
        Self {
            ocr,
            trans,
            fetch,
            capabilities: OnceLock::new(),
        }
    }

    /// Discover tool availability and versions (cached; at most one `--version` probe per tool).
    pub fn capabilities(&self) -> BTreeMap<String, ToolCapability> {
        self.capabilities
            .get_or_init(|| {
                let mut map = BTreeMap::new();
                map.insert("fetch".to_string(), self.fetch.capability());
                map.insert("ocr".to_string(), self.ocr.capability());
                map.insert("trans".to_string(), self.trans.capability());
                map
            })
            .clone()
    }

    pub fn capability(&self, tool: &str) -> Option<ToolCapability> {
        self.capabilities().get(tool).cloned()
    }

    /// Execute one protocol operation. Tool failures are returned as `RunResult` envelopes.
    pub fn run(&self, request: &ToolRequest, options: RunOptions<'_>) -> RunResult {
        let RunOptions {
            on_event,
            event_file,
            cancel,
            timeout,
        } = options;
        let tool = request.tool().to_string();
        let known_tool = matches!(tool.as_str(), "ocr" | "trans" | "fetch");
        let caps = self.capabilities();
        let cap = caps.get(&tool).cloned();
        let tool_version = cap
            .as_ref()
            .map(|capability| capability.tool_version.clone())
            .unwrap_or_default();
        let job_id = request
            .job_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(generate_job_id);

        let mut emitter = match EventEmitter::new(&tool, &job_id, on_event, event_file.as_deref()) {
            Ok(emitter) => emitter,
            Err(error) => {
                let (status, info) = error.classify(&tool);
                return failed_result(&tool, &tool_version, &job_id, &status, info, Map::new());
            }
        };

        if !known_tool || !request.operation.contains('.') {
            let error = ErrorInfo::new(
                "unsupported",
                format!("unsupported operation `{}`", request.operation),
            )
            .with_stage(&tool);
            let (status, payload) = terminal_failure_payload(STATUS_FAILED, &error);
            emitter.emit("run", EVENT_STATE_FAILED, payload);
            return failed_result(&tool, &tool_version, &job_id, &status, error, Map::new());
        }

        let Some(capability) = cap.as_ref() else {
            let error = ErrorInfo::new(
                "unsupported",
                format!("tool `{tool}` is not part of this SDK build"),
            );
            let (status, payload) = terminal_failure_payload(STATUS_FAILED, &error);
            emitter.emit("run", EVENT_STATE_FAILED, payload);
            return failed_result(&tool, &tool_version, &job_id, &status, error, Map::new());
        };

        if !capability.available {
            let reason = capability
                .details
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("tool executable was not found");
            let error = ErrorInfo::new("not_installed", format!("{tool} is unavailable: {reason}"))
                .with_stage(&tool)
                .with_remediation("Install the tool or configure its executable path.")
                .with_details(capability.details.clone());
            let (status, payload) = terminal_failure_payload(STATUS_FAILED, &error);
            emitter.emit("run", EVENT_STATE_FAILED, payload);
            return failed_result(&tool, &tool_version, &job_id, &status, error, Map::new());
        }

        if !capability
            .operations
            .iter()
            .any(|operation| operation == &request.operation)
        {
            let error = ErrorInfo::new(
                "unsupported",
                format!(
                    "operation `{}` is not supported by {} {}",
                    request.operation, tool, tool_version
                ),
            )
            .with_stage(&tool);
            let (status, payload) = terminal_failure_payload(STATUS_FAILED, &error);
            emitter.emit("run", EVENT_STATE_FAILED, payload);
            return failed_result(&tool, &tool_version, &job_id, &status, error, Map::new());
        }

        let tool_static: &'static str = match tool.as_str() {
            "ocr" => "ocr",
            "trans" => "trans",
            "fetch" => "fetch",
            _ => "",
        };
        let mut ctx = RunContext::new(
            tool_static,
            tool_version.clone(),
            job_id.clone(),
            emitter,
            cancel,
            timeout,
        );

        let outcome = match tool_static {
            "ocr" => self.ocr.run(request, &mut ctx),
            "trans" => self.trans.run(request, &mut ctx),
            "fetch" => self.fetch.run(request, &mut ctx),
            _ => Err(SdkError::invalid("unknown tool")),
        };

        match outcome {
            Ok(mut result) => {
                result.protocol_version = PROTOCOL_VERSION.to_string();
                result.tool = tool.clone();
                result.tool_version = tool_version.clone();
                result.job_id = job_id.clone();
                let state = match result.status.as_str() {
                    STATUS_SUCCEEDED | STATUS_PARTIAL => EVENT_STATE_DONE,
                    STATUS_CANCELLED => EVENT_STATE_CANCELLED,
                    _ => EVENT_STATE_FAILED,
                };
                let mut payload = Map::new();
                payload.insert("status".to_string(), Value::String(result.status.clone()));
                payload.insert(
                    "artifacts".to_string(),
                    Value::from(result.artifacts.len() as u64),
                );
                if let Some(error) = result.error.as_ref() {
                    payload.insert(
                        "error".to_string(),
                        serde_json::to_value(error).unwrap_or(Value::Null),
                    );
                }
                ctx.emit("run", state, payload);
                result
            }
            Err(error) => {
                let (status, info) = error.classify(tool_static);
                let state = if status == STATUS_CANCELLED {
                    EVENT_STATE_CANCELLED
                } else {
                    EVENT_STATE_FAILED
                };
                let mut payload = Map::new();
                payload.insert("status".to_string(), Value::String(status.clone()));
                payload.insert(
                    "error".to_string(),
                    serde_json::to_value(&info).unwrap_or(Value::Null),
                );
                ctx.emit("run", state, payload);
                let mut metrics = Map::new();
                metrics.insert("duration_ms".to_string(), Value::from(ctx.elapsed_ms()));
                failed_result(&tool, &tool_version, &job_id, &status, info, metrics)
            }
        }
    }
}

fn terminal_failure_payload(status: &str, error: &ErrorInfo) -> (String, Map<String, Value>) {
    let mut payload = Map::new();
    payload.insert("status".to_string(), Value::String(status.to_string()));
    payload.insert(
        "error".to_string(),
        serde_json::to_value(error).unwrap_or(Value::Null),
    );
    (status.to_string(), payload)
}

fn failed_result(
    tool: &str,
    tool_version: &str,
    job_id: &str,
    status: &str,
    error: ErrorInfo,
    metrics: Map<String, Value>,
) -> RunResult {
    RunResult {
        protocol_version: PROTOCOL_VERSION.to_string(),
        tool: tool.to_string(),
        tool_version: tool_version.to_string(),
        job_id: job_id.to_string(),
        status: status.to_string(),
        artifacts: Vec::new(),
        metrics,
        warnings: Vec::new(),
        error: Some(error),
        metadata: Map::new(),
    }
}

fn generate_job_id() -> String {
    let counter = JOB_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{:x}{:x}{:x}", std::process::id(), nanos, counter)
}
