//! Per-run execution context.

use serde_json::Map;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::error::SdkError;
use crate::events::EventEmitter;
use crate::models::{Artifact, ErrorInfo, RunResult, PROTOCOL_VERSION, STATUS_SUCCEEDED};

pub struct RunContext<'a> {
    pub tool: &'static str,
    pub tool_version: String,
    pub job_id: String,
    pub emitter: EventEmitter<'a>,
    pub cancel: Option<Arc<AtomicBool>>,
    pub timeout: Option<Duration>,
    pub started: Instant,
}

impl<'a> RunContext<'a> {
    pub(crate) fn new(
        tool: &'static str,
        tool_version: String,
        job_id: String,
        emitter: EventEmitter<'a>,
        cancel: Option<Arc<AtomicBool>>,
        timeout: Option<Duration>,
    ) -> Self {
        Self {
            tool,
            tool_version,
            job_id,
            emitter,
            cancel,
            timeout,
            started: Instant::now(),
        }
    }

    pub fn emit(&mut self, stage: &str, state: &str, payload: Map<String, serde_json::Value>) {
        self.emitter.emit(stage, state, payload);
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    pub fn check_cancelled(&self) -> Result<(), SdkError> {
        if self.is_cancelled() {
            Err(SdkError::Cancelled("operation cancelled".to_string()))
        } else {
            Ok(())
        }
    }

    pub(crate) fn finish(
        &self,
        status: &str,
        artifacts: Vec<Artifact>,
        metrics: Map<String, serde_json::Value>,
        warnings: Vec<String>,
        error: Option<ErrorInfo>,
        metadata: Map<String, serde_json::Value>,
    ) -> RunResult {
        let mut metrics = metrics;
        metrics
            .entry("duration_ms".to_string())
            .or_insert_with(|| serde_json::Value::from(self.elapsed_ms()));
        RunResult {
            protocol_version: PROTOCOL_VERSION.to_string(),
            tool: self.tool.to_string(),
            tool_version: self.tool_version.clone(),
            job_id: self.job_id.clone(),
            status: status.to_string(),
            artifacts,
            metrics,
            warnings,
            error,
            metadata,
        }
    }

    pub(crate) fn finish_ok(
        &self,
        artifacts: Vec<Artifact>,
        metrics: Map<String, serde_json::Value>,
        warnings: Vec<String>,
        metadata: Map<String, serde_json::Value>,
    ) -> RunResult {
        self.finish(
            STATUS_SUCCEEDED,
            artifacts,
            metrics,
            warnings,
            None,
            metadata,
        )
    }
}
