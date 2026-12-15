use super::BotId;
use crate::ipc::proto::v1::BotActionFrame;
use crate::operation::{
    MoveTo, MoveToRequest, OperationContext, OperationRejection, OperationStatus,
};

/// Actor-local identities include the bot so a token cannot target a different bot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionId(pub(super) BotId, pub(super) u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControlEpoch(pub(super) BotId, pub(super) u64);

#[derive(Clone, Copy, Debug)]
pub enum OperationRequest {
    MoveTo(MoveToRequest),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartError {
    StaleEpoch,
    Busy,
    Rejected(OperationRejection),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelError {
    StaleEpoch,
    ExecutionMismatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopError {
    StaleEpoch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OperationResult {
    pub bot_id: BotId,
    pub execution_id: ExecutionId,
    pub status: OperationStatus,
    /// Latest accepted observation, including when stopped between ticks.
    pub server_tick: u64,
}

#[derive(Default, Debug, PartialEq)]
pub struct RuntimeOutput {
    pub control: Option<BotActionFrame>,
    /// Only terminal statuses are emitted, once per accepted operation.
    pub result: Option<OperationResult>,
}

pub(super) struct Execution {
    pub id: ExecutionId,
    pub operation: Box<MoveTo>,
}

impl Execution {
    pub fn start(
        id: ExecutionId,
        request: OperationRequest,
        ctx: &OperationContext<'_>,
    ) -> Result<Self, StartError> {
        let operation = match request {
            OperationRequest::MoveTo(req) => {
                MoveTo::start(req, ctx).map_err(StartError::Rejected)?
            }
        };
        Ok(Self {
            id,
            operation: Box::new(operation),
        })
    }

    /// Consume the execution so a later command cannot report it again.
    pub fn finish(self, status: OperationStatus, server_tick: u64) -> OperationResult {
        debug_assert_ne!(status, OperationStatus::Running);
        OperationResult {
            bot_id: self.id.0,
            execution_id: self.id,
            status,
            server_tick,
        }
    }
}
