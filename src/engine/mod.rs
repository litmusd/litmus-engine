//! Local routing and ownership above the synchronous single-bot runtime.
mod config;
mod identity;

pub use config::{ConfigError, EngineConfig};
pub use identity::{ActorKey, ActorLifetime, DecisionToken, ExecutionRef, RouteError, SessionId};
