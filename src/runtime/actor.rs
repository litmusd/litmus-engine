use super::clock::{Advancement, BotClock};
use super::execution::{
    CancelError, ControlEpoch, Execution, ExecutionId, OperationProgress, OperationRequest,
    RuntimeOutput, StartError, StopError,
};
use super::perception::BotPerception;
use super::{BotObservation, Observation, PerceptionDebug, PreviewError, PreviewRun, WorldView};
use crate::action::{TickContext, emit_clean_stop};
use crate::control::BotActionBuilder;
use crate::ipc::proto::v1::{BotEventBatch, BotTickState};
use crate::operation::{
    InterruptReason, MoveToProgress, OperationContext, OperationRejection, OperationStatus,
    PathFollower,
};
use crate::reflex::{RecoveryOutcome, ReflexController};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BotId(pub u32);

pub struct BotActor {
    id: BotId,
    clock: BotClock,
    perception: BotPerception,
    reflex: ReflexController,
    active: Option<Execution>,
    pending: Option<PreviewRun>,
    preview_error: Option<PreviewError>,
    progress: Option<OperationProgress>,
    last_execution: u64,
    generation: u64,
}

impl BotActor {
    pub fn new(id: BotId) -> Self {
        Self::with_scan_distance(id, 64.0)
    }

    /// Maximum range in blocks for both terrain and entity scans.
    /// Panics if the distance is not positive and finite.
    pub fn with_scan_distance(id: BotId, max_dist: f32) -> Self {
        Self {
            id,
            clock: BotClock::default(),
            perception: BotPerception::new(max_dist),
            reflex: ReflexController::default(),
            active: None,
            pending: None,
            preview_error: None,
            progress: None,
            last_execution: 0,
            generation: 0,
        }
    }

    pub fn id(&self) -> BotId {
        self.id
    }

    pub fn observation(&self) -> Option<BotObservation<'_>> {
        let state = self.perception.state.as_deref()?;
        Some(BotObservation {
            bot_id: self.id,
            server_tick: state.server_tick,
            control_epoch: self.control_epoch(),
            state,
            visible_entities: &self.perception.entities,
            active_execution: self.active_execution(),
            active_reflex: self.active_reflex(),
            navigation_blocked: self.navigation_blocked(),
        })
    }

    pub fn perception_debug(&self) -> Option<PerceptionDebug<'_>> {
        self.perception.debug()
    }

    pub fn control_epoch(&self) -> ControlEpoch {
        ControlEpoch(self.id, self.generation)
    }

    pub fn active_execution(&self) -> Option<ExecutionId> {
        self.active.as_ref().map(|execution| execution.id)
    }

    pub fn follower(&self) -> Option<&PathFollower> {
        self.active.as_ref()?.follower()
    }

    /// Includes the final sample on the tick that completed or failed a MoveTo.
    pub fn movement_progress(&self) -> Option<MoveToProgress> {
        match self.progress {
            Some(OperationProgress::MoveTo(p)) => Some(p),
            _ => None,
        }
    }

    pub fn operation_progress(&self) -> Option<OperationProgress> {
        self.progress
    }

    /// Reserve the next advancing observation without accepting an operation yet.
    pub fn arm_preview(&mut self, epoch: ControlEpoch, run: PreviewRun) -> Result<(), StartError> {
        self.check_start(epoch)?;
        self.pending = Some(run);
        Ok(())
    }

    pub fn take_preview_error(&mut self) -> Option<PreviewError> {
        self.preview_error.take()
    }

    pub fn preview_armed(&self) -> bool {
        self.pending.is_some()
    }

    /// No ordinary operation. A reflex may still own the controls.
    pub fn is_idle(&self) -> bool {
        self.active.is_none() && self.pending.is_none()
    }

    pub fn active_reflex(&self) -> Option<InterruptReason> {
        self.reflex.active()
    }

    /// Includes exhausted recovery while the hazard persists.
    pub fn navigation_blocked(&self) -> bool {
        self.reflex.blocks_navigation()
            || self.perception.state.as_ref().is_some_and(|s| !s.is_alive)
    }

    /// Feed ordered batches before their matching (or next coalesced) observation.
    /// Only tick decides which response owns the controls.
    pub fn ingest_events(&mut self, batch: &BotEventBatch) {
        if batch.bot_id == self.id.0 {
            self.reflex.events(batch);
        }
    }

    fn check_start(&self, epoch: ControlEpoch) -> Result<OperationContext<'_>, StartError> {
        if epoch != self.control_epoch() {
            return Err(StartError::StaleEpoch);
        }
        if !self.is_idle() {
            return Err(StartError::Busy);
        }
        let state = self
            .perception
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
        Ok(OperationContext {
            tick: TickContext::new(state, &self.perception.fog),
            visibility: &self.perception.visibility,
        })
    }

    fn next_id(&self) -> ExecutionId {
        ExecutionId(
            self.id,
            self.last_execution
                .checked_add(1)
                .expect("execution IDs exhausted"),
        )
    }

    /// Admit against the latest observation. Controls begin on the next advancing tick.
    pub fn start_operation(
        &mut self,
        epoch: ControlEpoch,
        request: OperationRequest,
    ) -> Result<ExecutionId, StartError> {
        let ctx = self.check_start(epoch)?;
        let id = self.next_id();
        self.active = Some(Execution::start(id, request, &ctx, self.clock.now())?);
        self.last_execution = id.1;
        self.progress = self.active.as_ref().and_then(Execution::progress);
        Ok(id)
    }

    fn admit_preview(&mut self, run: PreviewRun) -> Result<(), PreviewError> {
        use PreviewError::Rejected;
        let epoch = self.control_epoch();
        match run {
            PreviewRun::Dynamic(request) => {
                self.start_operation(epoch, OperationRequest::MoveTo(request))
                    .map_err(Rejected)?;
            }
            PreviewRun::Fixed {
                start,
                target,
                steps,
                allow_water,
            } => {
                let ctx = self.check_start(epoch).map_err(Rejected)?;
                if ctx.tick.feet_block() != start {
                    return Err(PreviewError::StartChanged);
                }
                ctx.admit_walk_target(target)
                    .map_err(|e| Rejected(StartError::Rejected(e)))?;
                let id = self.next_id();
                self.active =
                    Some(Execution::fixed(id, start, steps, allow_water).map_err(Rejected)?);
                self.last_execution = id.1;
            }
        }
        Ok(())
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
        self.perception.reset();
        self.clock = BotClock::default();
        self.reflex = ReflexController::default();
        output
    }

    fn invalidate_epoch(&mut self) {
        self.pending = None;
        self.preview_error = None;
        self.progress = None;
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
                Some(reason) => active.operation().1.interrupt(reason, &mut out),
                None => active.operation().1.cancel(&mut out),
            };
            let state = self
                .perception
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

    /// Scan personal observations only after identity and tick validation.
    pub fn tick_world(
        &mut self,
        state: Box<BotTickState>,
        world: &WorldView<'_>,
        advancement: Advancement,
    ) -> RuntimeOutput {
        self.advance(state, advancement, |p, state| p.scan(state, world))
    }

    /// Apply a trusted synthetic observation through the same execution path.
    pub fn tick(&mut self, input: Observation<'_>) -> RuntimeOutput {
        self.advance(input.state, input.advancement, |p, _| {
            p.inject(input.hits, input.cells)
        })
    }

    fn advance(
        &mut self,
        state: Box<BotTickState>,
        advancement: Advancement,
        observe: impl FnOnce(&mut BotPerception, &BotTickState),
    ) -> RuntimeOutput {
        if state.bot_id != self.id.0 {
            return RuntimeOutput::default();
        }
        let Some(now) = self.clock.observe(state.server_tick, advancement) else {
            return RuntimeOutput::default();
        };
        self.perception.update(state, observe);
        self.preview_error = None;
        let state = self.perception.state.as_deref().expect("fresh observation");
        let tick = TickContext::new(state, &self.perception.fog);
        let operation = self.active.as_mut().map(Execution::operation);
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
                scan_summary: None,
            };
        }
        if !state.is_alive
            || self.reflex.blocks_navigation()
            || matches!(advancement, Advancement::Frozen)
        {
            return RuntimeOutput::default();
        }
        self.progress = None;
        if let Some(run) = self.pending.take()
            && let Err(err) = self.admit_preview(run)
        {
            self.preview_error = Some(err);
            return RuntimeOutput::default();
        }
        let Some(mut active) = self.active.take() else {
            return RuntimeOutput::default();
        };
        let state = self.perception.state.as_deref().expect("fresh observation");
        let ctx = OperationContext {
            tick: TickContext::new(state, &self.perception.fog),
            visibility: &self.perception.visibility,
        };
        let mut out = BotActionBuilder::new(self.id.0);
        let (status, scan_summary) = active.tick(now, &ctx, &self.perception.entities, &mut out);
        self.progress = active.progress();
        let result = if status == OperationStatus::Running {
            self.active = Some(active);
            None
        } else {
            Some(active.finish(status, state.server_tick))
        };
        RuntimeOutput {
            control: (!out.is_empty()).then(|| out.build()),
            result,
            scan_summary,
            ..Default::default()
        }
    }
}
