//! Synchronous single-bot execution over personal observations. No transport or scheduling.
mod actor;
mod clock;
mod execution;

pub use actor::{BotActor, BotId, Observation};
pub use clock::Advancement;
pub use execution::{
    CancelError, ControlEpoch, ExecutionId, OperationRequest, OperationResult, RuntimeOutput,
    StartError, StopError,
};

#[cfg(test)]
mod tests;
