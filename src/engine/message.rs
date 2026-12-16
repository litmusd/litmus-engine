use super::{ActorKey, DecisionToken, ExecutionRef, RouteError};
use crate::ipc::proto::v1::BotTickState;
use crate::runtime::{Advancement, CancelError, OperationRequest, StartError, StopError};

#[derive(Debug)]
pub struct Routed<T> {
    pub key: ActorKey,
    pub payload: T,
}

#[derive(Debug)]
pub struct StateInput {
    pub state: Box<BotTickState>,
    pub advancement: Advancement,
}

/// Commands carry their original route in the decision, not a fresh lookup by bot ID.
#[derive(Debug)]
pub enum ActorCommand {
    Start(DecisionToken, OperationRequest),
    Cancel(DecisionToken, ExecutionRef),
    Abort(DecisionToken),
}

#[derive(Debug, PartialEq, Eq)]
pub enum CommandError {
    Route(RouteError),
    Start(StartError),
    Cancel(CancelError),
    Abort(StopError),
}
