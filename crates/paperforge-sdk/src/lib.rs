//! Independent PaperForge SDK (protocol 0.1.0).
//!
//! The crate is a thin, zero-tool-dependency client over the stable CLI/JSON
//! boundaries of PaperForge-ocr, PaperForge-trans, and PaperForge-fetch.
//! The SDK version (`0.3.0`) and the protocol version (`0.1.0`) are independent
//! from each tool's own version; every capability/result reports the tool
//! version that handled the request.

pub mod adapters;
pub mod artifacts;
pub mod client;
pub mod context;
pub mod error;
pub mod events;
pub mod models;
pub mod options;
pub mod process;

pub use adapters::ToolAdapter;
pub use artifacts::ArtifactHashMode;
pub use client::{ClientConfig, PaperForgeClient, RunOptions};
pub use context::RunContext;
pub use error::{redact_secrets, PaperForgeError, SdkError};
pub use events::{read_events, EventEmitter};
pub use models::{
    Artifact, ErrorInfo, Event, RunResult, ToolCapability, ToolRequest, EVENT_STATE_CANCELLED,
    EVENT_STATE_DONE, EVENT_STATE_FAILED, EVENT_STATE_PROGRESS, EVENT_STATE_STARTED,
    PROTOCOL_VERSION, STATUS_CANCELLED, STATUS_FAILED, STATUS_PARTIAL, STATUS_SUCCEEDED,
};
pub use process::ToolCommand;

pub const SDK_VERSION: &str = env!("CARGO_PKG_VERSION");
