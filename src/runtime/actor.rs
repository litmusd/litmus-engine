use super::clock::{Advancement, BotClock};
use super::execution::{
    CancelError, ControlEpoch, Execution, ExecutionId, OperationRequest, RuntimeOutput, StartError,
    StopError,
};
use crate::action::{TickContext, emit_clean_stop};
use crate::control::BotActionBuilder;
use crate::ipc::proto::v1::{BotEventBatch, BotTickState};
use crate::nav::BlockPos;
use crate::operation::{
    InterruptReason, Operation, OperationContext, OperationRejection, OperationStatus,
};
use crate::reflex::{OperationKind, RecoveryOutcome, ReflexController};
use crate::vision::{FogOfWar, HitGrid, NavCell, VisibilityFrame};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BotId(pub u32);

/// Synthetic input for one bot. Hits and observed
/// cells must come from this observation, not from unobserved world data.
pub struct Observation<'a> {
    pub state: Box<BotTickState>,
    pub hits: &'a HitGrid,
    pub cells: &'a [(BlockPos, NavCell)],
    pub advancement: Advancement,
}

pub struct BotActor {
    id: BotId,
    clock: BotClock,
    state: Option<Box<BotTickState>>,
    fog: FogOfWar,
    visibility: VisibilityFrame,
    reflex: ReflexController,
    active: Option<Execution>,
    last_execution: u64,
    generation: u64,
}

impl BotActor {
    pub fn new(id: BotId) -> Self {
        Self {
            id,
            clock: BotClock::default(),
            state: None,
            fog: FogOfWar::new(),
            visibility: VisibilityFrame::default(),
            reflex: ReflexController::default(),
            active: None,
            last_execution: 0,
            generation: 0,
        }
    }

    pub fn id(&self) -> BotId {
        self.id
    }

    pub fn control_epoch(&self) -> ControlEpoch {
        ControlEpoch(self.id, self.generation)
    }

    pub fn active_execution(&self) -> Option<ExecutionId> {
        self.active.as_ref().map(|execution| execution.id)
    }

    /// No ordinary operation. A reflex may still own the controls.
    pub fn is_idle(&self) -> bool {
        self.active.is_none()
    }

    pub fn active_reflex(&self) -> Option<InterruptReason> {
        self.reflex.active()
    }

    /// Includes exhausted recovery while the hazard persists.
    pub fn navigation_blocked(&self) -> bool {
        self.reflex.blocks_navigation() || self.state.as_ref().is_some_and(|s| !s.is_alive)
    }

    /// Feed ordered batches before their matching (or next coalesced) observation.
    /// Only tick decides which response owns the controls.
    pub fn ingest_events(&mut self, batch: &BotEventBatch) {
        if batch.bot_id == self.id.0 {
            self.reflex.events(batch);
        }
    }

    /// Admit against the latest observation. Controls begin on the next advancing tick.
    pub fn start_operation(
        &mut self,
        epoch: ControlEpoch,
        request: OperationRequest,
    ) -> Result<ExecutionId, StartError> {
        if epoch != self.control_epoch() {
            return Err(StartError::StaleEpoch);
        }
        if self.active.is_some() {
            return Err(StartError::Busy);
        }
        let state = self
            .state
            .as_deref()
            .ok_or(StartError::Rejected(OperationRejection::MissingObservation))?;
        if !state.is_alive {
            return Err(StartError::Dead);
        }
        if self.active_reflex().is_some() {
            return Err(StartError::ReflexActive);
        }
        if self.navigation_blocked() {
            return Err(StartError::NavigationBlocked);
        }
        let ctx = OperationContext {
            tick: TickContext::new(state, &self.fog),
            visibility: &self.visibility,
        };
        let next = self
            .last_execution
            .checked_add(1)
            .expect("execution IDs exhausted");
        let id = ExecutionId(self.id, next);
        self.active = Some(Execution::start(id, request, &ctx, self.clock.now())?);
        self.last_execution = next;
        Ok(id)
    }

    /// Stop only the named execution, even when the simulation is frozen.
    pub fn cancel_operation(
        &mut self,
        epoch: ControlEpoch,
        id: ExecutionId,
    ) -> Result<RuntimeOutput, CancelError> {
        if epoch != self.control_epoch() {
            return Err(CancelError::StaleEpoch);
        }
        if self.active_execution() != Some(id) {
            return Err(CancelError::ExecutionMismatch);
        }
        Ok(self.stop(None))
    }

    /// Revoke ordinary decisions, even when idle. Never override survival controls.
    pub fn abort_control_epoch(&mut self, epoch: ControlEpoch) -> Result<RuntimeOutput, StopError> {
        if epoch != self.control_epoch() {
            return Err(StopError::StaleEpoch);
        }
        if self.active_reflex().is_some() {
            self.invalidate_epoch();
            return Ok(RuntimeOutput::default());
        }
        Ok(self.stop(None))
    }

    /// Privileged lifecycle transition. The next observation establishes a new clock baseline.
    pub fn reset(&mut self) -> RuntimeOutput {
        let output = self.stop(Some(InterruptReason::ControllerStop));
        self.state = None;
        self.fog.clear();
        self.visibility = VisibilityFrame::default();
        self.clock = BotClock::default();
        self.reflex = ReflexController::default();
        output
    }

    fn invalidate_epoch(&mut self) {
        self.generation = self
            .generation
            .checked_add(1)
            .expect("control epochs exhausted");
    }

    fn stop(&mut self, interrupt: Option<InterruptReason>) -> RuntimeOutput {
        self.invalidate_epoch();
        let mut out = BotActionBuilder::new(self.id.0);
        let result = if let Some(mut active) = self.active.take() {
            let status = match interrupt {
                Some(reason) => active.operation.interrupt(reason, &mut out),
                None => active.operation.cancel(&mut out),
            };
            let state = self
                .state
                .as_ref()
                .expect("active execution requires observation");
            Some(active.finish(status, state.server_tick))
        } else {
            emit_clean_stop(&mut out);
            None
        };
        RuntimeOutput {
            control: Some(out.build()),
            result,
            ..Default::default()
        }
    }

    /// Apply one observation. Never replay missed controls or mutate knowledge on stale input.
    pub fn tick(&mut self, input: Observation<'_>) -> RuntimeOutput {
        let state = input.state;
        if state.bot_id != self.id.0 {
            return RuntimeOutput::default();
        }
        let Some(now) = self.clock.observe(state.server_tick, input.advancement) else {
            return RuntimeOutput::default();
        };
        if self
            .state
            .as_ref()
            .is_some_and(|old| old.dimension != state.dimension)
        {
            self.fog.clear();
        }
        for &(pos, cell) in input.cells {
            self.fog.set(pos.x, pos.y, pos.z, cell);
        }
        let pos = BlockPos::from_f64(state.x, state.y, state.z);
        self.fog.record_bot_contact(
            pos.x,
            pos.y,
            pos.z,
            state.on_ground,
            state.in_water,
            state.in_lava,
        );
        self.visibility.update(&state, input.hits);
        let state = self.state.insert(state);
        let tick = TickContext::new(state, &self.fog);
        let operation = self.active.as_mut().map(|active| {
            (
                OperationKind::MoveTo,
                active.operation.as_mut() as &mut dyn Operation,
            )
        });
        if let Some(frame) = self.reflex.tick(&tick, now, operation) {
            // The controller already interrupted the operation and built its replacement frame.
            let result = frame.interrupt.and_then(|reason| {
                self.active.take().map(|active| {
                    active.finish(OperationStatus::Interrupted(reason), state.server_tick)
                })
            });
            let started = frame.interrupt.or_else(|| match frame.report?.outcome {
                RecoveryOutcome::Preempted(reason) => Some(reason),
                _ => self.reflex.active(),
            });
            if started.is_some() {
                self.invalidate_epoch();
            }
            return RuntimeOutput {
                control: Some(frame.controls),
                result,
                reflex_started: started,
                reflex_report: frame.report,
            };
        }
        if !state.is_alive
            || self.reflex.blocks_navigation()
            || matches!(input.advancement, Advancement::Frozen)
        {
            return RuntimeOutput::default();
        }
        let Some(mut active) = self.active.take() else {
            return RuntimeOutput::default();
        };
        let ctx = OperationContext {
            tick,
            visibility: &self.visibility,
        };
        let mut out = BotActionBuilder::new(self.id.0);
        let status = active
            .operation
            .tick_at(active.operation_time(now), &ctx, &mut out);
        let result = if status == OperationStatus::Running {
            self.active = Some(active);
            None
        } else {
            Some(active.finish(status, state.server_tick))
        };
        RuntimeOutput {
            control: (!out.is_empty()).then(|| out.build()),
            result,
            ..Default::default()
        }
    }
}
