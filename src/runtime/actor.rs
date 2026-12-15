use super::clock::{Advancement, BotClock};
use super::execution::{
    CancelError, ControlEpoch, Execution, ExecutionId, OperationRequest, RuntimeOutput, StartError,
    StopError,
};
use crate::action::{TickContext, emit_clean_stop};
use crate::control::BotActionBuilder;
use crate::ipc::proto::v1::BotTickState;
use crate::nav::BlockPos;
use crate::operation::{
    InterruptReason, Operation, OperationContext, OperationRejection, OperationStatus,
};
use crate::vision::{FogOfWar, HitGrid, NavCell, VisibilityFrame};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BotId(pub u32);

/// Synthetic input for one living bot in a single dimension. Hits and observed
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

    pub fn is_idle(&self) -> bool {
        self.active.is_none()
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
        let ctx = OperationContext {
            tick: TickContext::new(state, &self.fog),
            visibility: &self.visibility,
        };
        let next = self
            .last_execution
            .checked_add(1)
            .expect("execution IDs exhausted");
        let id = ExecutionId(self.id, next);
        self.active = Some(Execution::start(id, request, &ctx)?);
        self.last_execution = next;
        self.clock.anchor(state.server_tick);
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

    /// Release ordinary controls and invalidate outstanding decisions, even when idle.
    pub fn stop_all(&mut self, epoch: ControlEpoch) -> Result<RuntimeOutput, StopError> {
        if epoch != self.control_epoch() {
            return Err(StopError::StaleEpoch);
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
        output
    }

    fn stop(&mut self, interrupt: Option<InterruptReason>) -> RuntimeOutput {
        self.generation = self
            .generation
            .checked_add(1)
            .expect("control epochs exhausted");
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
        if matches!(input.advancement, Advancement::Frozen) {
            return RuntimeOutput::default();
        }
        let Some(mut active) = self.active.take() else {
            return RuntimeOutput::default();
        };
        let ctx = OperationContext {
            tick: TickContext::new(state, &self.fog),
            visibility: &self.visibility,
        };
        let mut out = BotActionBuilder::new(self.id.0);
        let status = active.operation.tick_at(now, &ctx, &mut out);
        let result = if status == OperationStatus::Running {
            self.active = Some(active);
            None
        } else {
            Some(active.finish(status, state.server_tick))
        };
        RuntimeOutput {
            control: (!out.is_empty()).then(|| out.build()),
            result,
        }
    }
}
