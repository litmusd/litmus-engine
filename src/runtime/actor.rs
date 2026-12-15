use super::clock::{Advancement, BotClock};
use crate::action::TickContext;
use crate::control::BotActionBuilder;
use crate::ipc::proto::v1::{BotActionFrame, BotTickState};
use crate::nav::BlockPos;
use crate::operation::{
    MoveTo, MoveToRequest, OperationContext, OperationRejection, OperationStatus,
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

#[derive(Clone, Copy, Debug)]
pub enum OperationRequest {
    MoveTo(MoveToRequest),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartError {
    Busy,
    Rejected(OperationRejection),
}

#[derive(Default, Debug, PartialEq)]
pub struct TickOutput {
    pub control: Option<BotActionFrame>,
    /// Only terminal statuses are emitted, once per accepted operation.
    pub result: Option<OperationStatus>,
}

enum ActiveOperation {
    MoveTo(Box<MoveTo>),
}

pub struct BotActor {
    id: BotId,
    clock: BotClock,
    state: Option<Box<BotTickState>>,
    fog: FogOfWar,
    visibility: VisibilityFrame,
    active: Option<ActiveOperation>,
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
        }
    }

    pub fn is_idle(&self) -> bool {
        self.active.is_none()
    }

    /// Admit against the latest observation. Controls begin on the next advancing tick.
    pub fn start_operation(&mut self, request: OperationRequest) -> Result<(), StartError> {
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
        let operation = match request {
            OperationRequest::MoveTo(req) => ActiveOperation::MoveTo(Box::new(
                MoveTo::start(req, &ctx).map_err(StartError::Rejected)?,
            )),
        };
        self.clock.anchor(state.server_tick);
        self.active = Some(operation);
        Ok(())
    }

    /// Apply one observation. Never replay missed controls or mutate knowledge on stale input.
    pub fn tick(&mut self, input: Observation<'_>) -> TickOutput {
        let state = input.state;
        if state.bot_id != self.id.0 {
            return TickOutput::default();
        }
        let Some(now) = self.clock.observe(state.server_tick, input.advancement) else {
            return TickOutput::default();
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
            return TickOutput::default();
        }
        let Some(active) = &mut self.active else {
            return TickOutput::default();
        };
        let ctx = OperationContext {
            tick: TickContext::new(state, &self.fog),
            visibility: &self.visibility,
        };
        let mut out = BotActionBuilder::new(self.id.0);
        let status = match active {
            ActiveOperation::MoveTo(op) => op.tick_at(now, &ctx, &mut out),
        };
        let result = if status == OperationStatus::Running {
            None
        } else {
            self.active = None;
            Some(status)
        };
        TickOutput {
            control: (!out.is_empty()).then(|| out.build()),
            result,
        }
    }
}
