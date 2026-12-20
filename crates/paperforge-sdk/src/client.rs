//! Unified PaperForge client: pluggable adapters, lazy capability discovery,
//! dispatch, events, and error envelopes.

use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::adapters::embed::EmbedAdapter;
use crate::adapters::fetch::FetchAdapter;
use crate::adapters::ocr::OcrAdapter;
use crate::adapters::trans::TransAdapter;
use crate::adapters::{resolve_command, ToolAdapter};
use crate::artifacts::ArtifactHashMode;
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

fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Optional overrides for tool executables, enabled built-ins, custom adapters,
/// and default environment variables. Defaults resolve PATH and env vars.
#[derive(Clone, Default)]
pub struct ClientConfig {
    pub ocr_command: Option<ToolCommand>,
    pub trans_command: Option<ToolCommand>,
    pub fetch_command: Option<ToolCommand>,
    pub embed_command: Option<ToolCommand>,
    pub enabled_tools: Option<Vec<String>>,
    pub custom_adapters: Vec<Arc<dyn ToolAdapter>>,
    pub default_envs: Vec<(String, String)>,
}

impl fmt::Debug for ClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let adapter_names: Vec<&str> = self
            .custom_adapters
            .iter()
            .map(|adapter| adapter.tool_name())
            .collect();
        f.debug_struct("ClientConfig")
            .field("ocr_command", &self.ocr_command)
            .field("trans_command", &self.trans_command)
            .field("fetch_command", &self.fetch_command)
            .field("embed_command", &self.embed_command)
            .field("enabled_tools", &self.enabled_tools)
            .field("custom_adapters", &adapter_names)
            .field("default_envs", &self.default_envs)
            .finish()
    }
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

    pub fn with_embed_command(mut self, command: ToolCommand) -> Self {
        self.embed_command = Some(command);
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

    pub fn with_embed_binary(mut self, path: impl Into<PathBuf>) -> Self {
        self.embed_command = Some(ToolCommand::new(path));
        self
    }

    /// Restrict which built-in tools (`ocr`, `trans`, `fetch`, `embed`) are registered.
    /// Custom adapters added via [`Self::with_adapter`] are always registered.
    pub fn with_enabled_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.enabled_tools = Some(tools.into_iter().map(Into::into).collect());
        self
    }

    /// Register a custom [`ToolAdapter`] (or override a built-in tool by name).
    pub fn with_adapter(mut self, adapter: Arc<dyn ToolAdapter>) -> Self {
        self.custom_adapters.push(adapter);
        self
    }

    /// Add a default environment variable passed to every run (overridable by
    /// [`RunOptions::env`] and adapter-specific environment variables).
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.default_envs.push((key.into(), value.into()));
        self
    }

    /// Add multiple default environment variables passed to every run.
    pub fn with_envs<I, K, V>(mut self, envs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.default_envs
            .extend(envs.into_iter().map(|(k, v)| (k.into(), v.into())));
        self
    }
}

/// Per-run options: event callback/file, cancellation flag, overall timeout,
/// environment overrides, working directory, and artifact hashing mode.
#[derive(Default)]
pub struct RunOptions<'a> {
    pub on_event: Option<&'a mut dyn FnMut(&Event)>,
    pub event_file: Option<PathBuf>,
    pub cancel: Option<Arc<AtomicBool>>,
    pub timeout: Option<Duration>,
    pub envs: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    pub hash_mode: ArtifactHashMode,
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

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.envs.push((key.into(), value.into()));
        self
    }

    pub fn envs<I, K, V>(mut self, envs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.envs
            .extend(envs.into_iter().map(|(k, v)| (k.into(), v.into())));
        self
    }

    pub fn cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    pub fn hash_mode(mut self, mode: ArtifactHashMode) -> Self {
        self.hash_mode = mode;
        self
    }
}

pub struct PaperForgeClient {
    adapters: RwLock<BTreeMap<String, Arc<dyn ToolAdapter>>>,
    capabilities: RwLock<BTreeMap<String, ToolCapability>>,
    default_envs: Vec<(String, String)>,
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
        let mut adapters: BTreeMap<String, Arc<dyn ToolAdapter>> = BTreeMap::new();
        let is_enabled = |name: &str| match &config.enabled_tools {
            None => true,
            Some(allowed) => allowed.iter().any(|tool| tool == name),
        };

        if is_enabled("ocr") {
            adapters.insert(
                "ocr".to_string(),
                Arc::new(OcrAdapter::new(resolve_command(
                    config.ocr_command,
                    "PAPERFORGE_OCR_BIN",
                    "paperforge-ocr",
                ))),
            );
        }
        if is_enabled("trans") {
            adapters.insert(
                "trans".to_string(),
                Arc::new(TransAdapter::new(resolve_command(
                    config.trans_command,
                    "PAPERFORGE_TRANS_BIN",
                    "paperforge-trans",
                ))),
            );
        }
        if is_enabled("fetch") {
            adapters.insert(
                "fetch".to_string(),
                Arc::new(FetchAdapter::new(resolve_command(
                    config.fetch_command,
                    "PAPERFORGE_FETCH_BIN",
                    "paperforge-fetch",
                ))),
            );
        }
        if is_enabled("embed") {
            adapters.insert(
                "embed".to_string(),
                Arc::new(EmbedAdapter::new(resolve_command(
                    config.embed_command,
                    "PAPERFORGE_EMBED_BIN",
                    "paperforge-embed",
                ))),
            );
        }

        for adapter in config.custom_adapters {
            adapters.insert(adapter.tool_name().to_string(), adapter);
        }

        Self {
            adapters: RwLock::new(adapters),
            capabilities: RwLock::new(BTreeMap::new()),
            default_envs: config.default_envs,
        }
    }

    /// Return the sorted list of currently registered tool names.
    pub fn registered_tools(&self) -> Vec<String> {
        read_lock(&self.adapters).keys().cloned().collect()
    }

    /// Discover tool availability and versions for all registered tools
    /// (lazy per-tool cache; at most one probe per tool until invalidated).
    pub fn capabilities(&self) -> BTreeMap<String, ToolCapability> {
        let tools = self.registered_tools();
        let mut out = BTreeMap::new();
        for tool in tools {
            if let Some(cap) = self.capability(&tool) {
                out.insert(tool, cap);
            }
        }
        out
    }

    /// Discover availability and version for a single registered tool.
    /// Probes only `tool` (never other registered tools) and caches the result.
    pub fn capability(&self, tool: &str) -> Option<ToolCapability> {
        if let Some(cap) = read_lock(&self.capabilities).get(tool) {
            return Some(cap.clone());
        }
        let adapter = read_lock(&self.adapters).get(tool).cloned()?;
        Some(self.resolve_capability(tool, &adapter))
    }

    fn resolve_capability(&self, tool: &str, adapter: &Arc<dyn ToolAdapter>) -> ToolCapability {
        if let Some(cap) = read_lock(&self.capabilities).get(tool) {
            return cap.clone();
        }
        let cap = adapter.capability();
        let still_current = read_lock(&self.adapters)
            .get(tool)
            .is_some_and(|current| Arc::ptr_eq(current, adapter));
        if still_current {
            write_lock(&self.capabilities).insert(tool.to_string(), cap.clone());
        }
        cap
    }

    /// Clear the cached capability entry for a single tool so the next query
    /// or run re-probes it.
    pub fn invalidate_capability(&self, tool: &str) {
        write_lock(&self.capabilities).remove(tool);
    }

    /// Clear cached capabilities for all tools.
    pub fn invalidate_all_capabilities(&self) {
        write_lock(&self.capabilities).clear();
    }

    /// Register (or replace) a [`ToolAdapter`] and invalidate any cached
    /// capability for its tool name.
    pub fn register_adapter(&self, adapter: Arc<dyn ToolAdapter>) {
        let name = adapter.tool_name().to_string();
        write_lock(&self.adapters).insert(name.clone(), adapter);
        write_lock(&self.capabilities).remove(&name);
    }

    /// Update the executable command for a built-in tool (`ocr`, `trans`,
    /// `fetch`, or `embed`) and invalidate its cached capability.
    pub fn set_tool_command(&self, tool: &str, command: ToolCommand) -> Result<(), SdkError> {
        let adapter: Arc<dyn ToolAdapter> = match tool {
            "ocr" => Arc::new(OcrAdapter::new(command)),
            "trans" => Arc::new(TransAdapter::new(command)),
            "fetch" => Arc::new(FetchAdapter::new(command)),
            "embed" => Arc::new(EmbedAdapter::new(command)),
            other => {
                return Err(SdkError::invalid(format!(
                    "cannot set command for non-builtin tool `{other}`; use register_adapter instead"
                )));
            }
        };
        write_lock(&self.adapters).insert(tool.to_string(), adapter);
        write_lock(&self.capabilities).remove(tool);
        Ok(())
    }

    /// Execute one protocol operation. Tool failures are returned as `RunResult` envelopes.
    /// Lazily probes only the requested tool, never other registered tools.
    pub fn run(&self, request: &ToolRequest, options: RunOptions<'_>) -> RunResult {
        let RunOptions {
            on_event,
            event_file,
            cancel,
            timeout,
            envs,
            cwd,
            hash_mode,
        } = options;
        let tool = request.tool().to_string();
        let has_dot = request.operation.contains('.');
        let adapter = if has_dot && !tool.is_empty() {
            read_lock(&self.adapters).get(&tool).cloned()
        } else {
            None
        };
        let cap = adapter
            .as_ref()
            .map(|adapter| self.resolve_capability(&tool, adapter));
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

        let Some(adapter) = adapter else {
            let error = ErrorInfo::new(
                "unsupported",
                format!("unsupported operation `{}`", request.operation),
            )
            .with_stage(&tool);
            let (status, payload) = terminal_failure_payload(STATUS_FAILED, &error);
            emitter.emit("run", EVENT_STATE_FAILED, payload);
            return failed_result(&tool, &tool_version, &job_id, &status, error, Map::new());
        };

        let Some(capability) = cap.as_ref() else {
            let error = ErrorInfo::new(
                "unsupported",
                format!("tool `{tool}` is not registered in this client"),
            )
            .with_stage(&tool);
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

        let mut merged_envs = self.default_envs.clone();
        merged_envs.extend(envs);

        let mut ctx = RunContext::new(
            tool.clone(),
            tool_version.clone(),
            job_id.clone(),
            emitter,
            cancel,
            timeout,
            merged_envs,
            cwd,
            hash_mode,
        );

        let outcome = adapter.run(request, &mut ctx);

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
                let (status, info) = error.classify(&tool);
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
