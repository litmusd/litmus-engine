use super::{Advancement, BotId, ControlEpoch, ExecutionId};
use crate::ipc::proto::v1::BotTickState;
use crate::nav::BlockPos;
use crate::operation::InterruptReason;
use crate::vision::{
    FogOfWar, HitGrid, LocalChunkGrid, NavCell, NavPalette, RetinaTable, TrackedEntity,
    VisibilityFrame, VisibleEntity,
};

/// Borrowed for one scan. The caller supplies the local terrain and entity slice
/// for the bot's dimension, and the palette corresponding to that terrain.
pub struct WorldView<'a> {
    pub terrain: &'a LocalChunkGrid<'a>,
    pub entities: &'a [TrackedEntity],
    pub palette: &'a NavPalette,
    pub retina: &'a RetinaTable,
}

/// Projection uses the current camera; the entity snapshot may be older.
pub struct ObservedEntity {
    pub source_tick: u64,
    pub entity: VisibleEntity,
}

impl std::borrow::Borrow<VisibleEntity> for ObservedEntity {
    fn borrow(&self) -> &VisibleEntity {
        &self.entity
    }
}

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
    pub visible_entities: &'a [ObservedEntity],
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
