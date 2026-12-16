//! Single-writer lifecycle metadata. Actor storage belongs to the assigned owners.
mod registry;

use super::{ActorKey, RouteError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WorkerId(usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Registration {
    key: ActorKey,
    worker: WorkerId,
}

#[allow(dead_code)] // Remaining transitions are wired in the next milestone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lifecycle {
    Creating,
    AwaitingObservation,
    Active,
    Suspended,
    Removing,
}

#[derive(Debug, PartialEq, Eq)]
enum Error {
    AlreadyRegistered,
    UnknownBot,
    Route(RouteError),
    InvalidTransition,
    OwnerFailure,
}
