use super::{BotId, ObservedEntity};
use crate::control::BotActionBuilder;
use crate::ipc::proto::v1::BotActionFrame;
use crate::nav::{BlockPos, GaitPolicy, PathStep};
use crate::operation::{
    InterruptReason, LookAtRequest, MoveTo, MoveToProgress, MoveToRequest, Operation,
    OperationContext, OperationRejection, OperationStatus, PathFollower, ScanRequest, Stationary,
    StationaryProgress, WaitRequest,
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
    Wait(WaitRequest),
    LookAt(LookAtRequest),
    Scan(ScanRequest),
}

#[derive(Clone, Copy, Debug)]
pub enum OperationProgress {
    MoveTo(MoveToProgress),
    Stationary(StationaryProgress),
}

#[derive(Debug, PartialEq)]
pub struct ScanSighting {
    pub entity_id: i32,
    pub position: [f32; 3],
    pub source_tick: u64,
    pub observed_tick: u64,
}

#[derive(Default, Debug, PartialEq)]
pub struct ScanSummary {
    pub viewpoints_completed: u8,
    /// Latest sighting for each of the first 64 distinct visible entities.
    pub entities_seen: Vec<ScanSighting>,
    pub truncated: bool,
}

impl ScanSummary {
    fn record(&mut self, tick: u64, entities: &[ObservedEntity]) {
        for obs in entities {
            let sighting = ScanSighting {
                entity_id: obs.entity.entity_id,
                position: obs.entity.pos,
                source_tick: obs.source_tick,
                observed_tick: tick,
            };
            if let Some(old) = self
                .entities_seen
                .iter_mut()
                .find(|s| s.entity_id == sighting.entity_id)
            {
                *old = sighting;
            } else if self.entities_seen.len() < 64 {
                self.entities_seen.push(sighting);
            } else {
                self.truncated = true;
            }
        }
    }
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
    /// Delivered with a successful Scan result only. Not current visibility.
    pub scan_summary: Option<ScanSummary>,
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
    Stationary {
        op: Stationary,
        offset: u64,
        summary: Option<ScanSummary>,
    },
}

impl Execution {
    pub fn start(
        id: ExecutionId,
        request: OperationRequest,
        ctx: &OperationContext<'_>,
        now: u64,
    ) -> Result<Self, StartError> {
        // Operations use the admission server tick as their simulation clock origin.
        let offset = ctx.tick.state.server_tick - now;
        let stationary = |op: Result<Stationary, OperationRejection>, summary| {
            op.map(|op| Run::Stationary {
                op,
                offset,
                summary,
            })
            .map_err(StartError::Rejected)
        };
        let run = match request {
            OperationRequest::MoveTo(req) => Run::Dynamic(
                Box::new(MoveTo::start(req, ctx).map_err(StartError::Rejected)?),
                offset,
            ),
            OperationRequest::Wait(req) => stationary(Stationary::wait(req, ctx), None)?,
            OperationRequest::LookAt(req) => stationary(Stationary::look(req, ctx), None)?,
            OperationRequest::Scan(req) => {
                stationary(Stationary::scan(req, ctx), Some(ScanSummary::default()))?
            }
        };
        Ok(Self { id, run })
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
            Run::Stationary { op, .. } => (
                match op.progress() {
                    StationaryProgress::Wait { .. } => OperationKind::Wait,
                    StationaryProgress::LookAt { .. } => OperationKind::LookAt,
                    StationaryProgress::Scan { .. } => OperationKind::Scan,
                },
                op,
            ),
        }
    }

    pub fn follower(&self) -> Option<&PathFollower> {
        match &self.run {
            Run::Dynamic(m, _) => m.follower(),
            Run::Fixed(f) => Some(f),
            Run::Stationary { .. } => None,
        }
    }

    pub fn progress(&self) -> Option<OperationProgress> {
        match &self.run {
            Run::Dynamic(m, _) => Some(OperationProgress::MoveTo(m.progress())),
            Run::Fixed(_) => None,
            Run::Stationary { op, .. } => Some(OperationProgress::Stationary(op.progress())),
        }
    }

    pub fn tick(
        &mut self,
        now: u64,
        ctx: &OperationContext<'_>,
        entities: &[ObservedEntity],
        out: &mut BotActionBuilder,
    ) -> (OperationStatus, Option<ScanSummary>) {
        match &mut self.run {
            Run::Dynamic(m, offset) => (m.tick_at(*offset + now, ctx, out), None),
            Run::Fixed(f) => (f.tick(ctx, out), None),
            Run::Stationary {
                op,
                offset,
                summary,
            } => {
                let status = op.tick_at(*offset + now, ctx, out);
                if let Some(evidence) = summary {
                    evidence.record(ctx.tick.state.server_tick, entities);
                    if let StationaryProgress::Scan { completed, .. } = op.progress() {
                        evidence.viewpoints_completed = completed;
                    }
                }
                let result = if status == OperationStatus::Completed {
                    summary.take()
                } else {
                    None
                };
                (status, result)
            }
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
