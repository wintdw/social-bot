//! Scan, caption edits and publish orchestration: the one layer that wires the
//! pure domain, the store and the destination adapters together.

pub mod browser_shot;
pub mod pipeline;
pub mod source_client;

pub use pipeline::{
    EditRequest, Pipeline, PipelineError, PublishOutcome, ScanResult, ScheduledOutcome,
    StatusSnapshot,
};
