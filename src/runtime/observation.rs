use super::{Advancement, BotId, ControlEpoch, ExecutionId};
use crate::ipc::proto::v1::BotTickState;
use crate::nav::BlockPos;
use crate::operation::InterruptReason;
use crate::vision::{FogOfWar, HitGrid, NavCell, VisibilityFrame};

/// Trusted synthetic input. Supply only this bot's current hits and observed cells.
pub struct Observation<'a> {
    pub state: Box<BotTickState>,
    pub hits: &'a HitGrid,
    pub cells: &'a [(BlockPos, NavCell)],
    pub advancement: Advancement,
}

/// Borrowed personal state, not a wire format. Missing inventory means unknown.
pub struct BotObservation<'a> {
    pub bot_id: BotId,
    pub server_tick: u64,
    pub control_epoch: ControlEpoch,
    pub state: &'a BotTickState,
    pub active_execution: Option<ExecutionId>,
    pub active_reflex: Option<InterruptReason>,
    pub navigation_blocked: bool,
}

/// Full-resolution personal data for inspection, never the backing world.
pub struct PerceptionDebug<'a> {
    pub hits: &'a HitGrid,
    pub fog: &'a FogOfWar,
    pub visibility: &'a VisibilityFrame,
}
