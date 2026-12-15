//! Synchronous single-bot execution over personal observations. No transport or scheduling.
mod actor;
mod clock;
mod execution;
mod observation;
mod perception;

pub use actor::{BotActor, BotId};
pub use clock::Advancement;
pub use execution::{
    CancelError, ControlEpoch, ExecutionId, OperationProgress, OperationRequest, OperationResult,
    PreviewError, PreviewRun, RuntimeOutput, ScanSighting, ScanSummary, StartError, StopError,
};
pub use observation::{BotObservation, Observation, ObservedEntity, PerceptionDebug, WorldView};

#[cfg(test)]
mod tests;
