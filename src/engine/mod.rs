//! Local routing and ownership above the synchronous single-bot runtime.
mod config;
mod identity;
mod message;
// Driven by the synchronous harness until the supervisor and workers are added.
#[cfg_attr(not(test), allow(dead_code))]
mod output;
#[cfg_attr(not(test), allow(dead_code))]
mod slot;
// The first production caller will be the threaded host. Exercise the same code offline.
#[cfg_attr(not(test), allow(dead_code))]
mod supervisor;

#[cfg(test)]
mod tests;

pub use config::{ConfigError, EngineConfig};
pub use identity::{ActorKey, ActorLifetime, DecisionToken, ExecutionRef, RouteError, SessionId};
pub use message::{ActorCommand, CommandError, Routed, StateInput};
