//! Synchronous single-bot execution over personal observations. No transport or scheduling.
mod actor;
mod clock;

pub use actor::{BotActor, BotId, Observation, OperationRequest, StartError, TickOutput};
pub use clock::Advancement;

#[cfg(test)]
mod tests;
