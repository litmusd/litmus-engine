use super::BotId;
use crate::control::BotActionBuilder;
use crate::ipc::proto::v1::BotActionFrame;
use crate::nav::{BlockPos, GaitPolicy, PathStep};
use crate::operation::{
    InterruptReason, MoveTo, MoveToProgress, MoveToRequest, Operation, OperationContext,
    OperationRejection, OperationStatus, PathFollower,
};
use crate::reflex::{InterruptionReport, OperationKind};

/// Actor-local identities include the bot so a token cannot target a different bot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionId(pub(super) BotId, pub(super) u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControlEpoch(pub(super) BotId, pub(super) u64);

impl ExecutionId {
    pub fn sequence(self) -> u64 {
        self.1
    }
}

impl ControlEpoch {
    pub fn generation(self) -> u64 {
        self.1
    }
}

/// Local debugger only: revalidate the displayed goal on the next advancing tick.
pub enum PreviewRun {
    Dynamic(MoveToRequest),
    Fixed {
        start: BlockPos,
        target: BlockPos,
        steps: Vec<PathStep>,
        allow_water: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewError {
    StartChanged,
    Rejected(StartError),
}

#[derive(Clone, Copy, Debug)]
pub enum OperationRequest {
    MoveTo(MoveToRequest),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartError {
    StaleEpoch,
    Busy,
    Dead,
    ReflexActive,
    NavigationBlocked,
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
    /// A new incident, including escalation from another recovery.
    pub reflex_started: Option<InterruptReason>,
    /// Independent of operation termination; may describe the previous incident.
    pub reflex_report: Option<InterruptionReport>,
}

pub(super) struct Execution {
    pub id: ExecutionId,
    run: Run,
}

enum Run {
    Dynamic(Box<MoveTo>, u64),
    Fixed(Box<PathFollower>),
}

impl Execution {
    pub fn start(
        id: ExecutionId,
        request: OperationRequest,
        ctx: &OperationContext<'_>,
        now: u64,
    ) -> Result<Self, StartError> {
        let operation = match request {
            OperationRequest::MoveTo(req) => {
                MoveTo::start(req, ctx).map_err(StartError::Rejected)?
            }
        };
        Ok(Self {
            id,
            // MoveTo measures time from the raw admission tick, not actor creation.
            run: Run::Dynamic(Box::new(operation), ctx.tick.state.server_tick - now),
        })
    }

    pub fn fixed(
        id: ExecutionId,
        start: BlockPos,
        steps: Vec<PathStep>,
        allow_water: bool,
    ) -> Result<Self, StartError> {
        let mut profile = PathFollower::walking_profile(GaitPolicy::Walk);
        profile.allow_water = allow_water;
        let follower = PathFollower::new(start, steps, &profile).map_err(StartError::Rejected)?;
        Ok(Self {
            id,
            run: Run::Fixed(Box::new(follower)),
        })
    }

    pub fn operation(&mut self) -> (OperationKind, &mut dyn Operation) {
        match &mut self.run {
            Run::Dynamic(m, _) => (OperationKind::MoveTo, m.as_mut()),
            Run::Fixed(f) => (OperationKind::FixedPath, f.as_mut()),
        }
    }

    pub fn follower(&self) -> Option<&PathFollower> {
        match &self.run {
            Run::Dynamic(m, _) => m.follower(),
            Run::Fixed(f) => Some(f),
        }
    }

    pub fn tick(
        &mut self,
        now: u64,
        ctx: &OperationContext<'_>,
        out: &mut BotActionBuilder,
    ) -> (OperationStatus, Option<MoveToProgress>) {
        match &mut self.run {
            Run::Dynamic(m, offset) => (m.tick_at(*offset + now, ctx, out), Some(m.progress())),
            Run::Fixed(f) => (f.tick(ctx, out), None),
        }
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
