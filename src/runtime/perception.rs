use super::PerceptionDebug;
use crate::ipc::proto::v1::BotTickState;
use crate::nav::BlockPos;
use crate::vision::{FogOfWar, HitGrid, NavCell, VisibilityFrame};

#[derive(Default)]
pub(super) struct BotPerception {
    pub state: Option<Box<BotTickState>>,
    pub fog: FogOfWar,
    pub visibility: VisibilityFrame,
    hits: HitGrid,
}

impl BotPerception {
    pub fn debug(&self) -> Option<PerceptionDebug<'_>> {
        self.state.as_ref()?;
        Some(PerceptionDebug {
            hits: &self.hits,
            fog: &self.fog,
            visibility: &self.visibility,
        })
    }

    pub fn reset(&mut self) {
        self.state = None;
        self.fog.clear();
        self.visibility = VisibilityFrame::default();
        self.hits.resize(0, 0);
    }

    pub fn inject(&mut self, hits: &HitGrid, cells: &[(BlockPos, NavCell)]) {
        self.hits.resize(hits.width(), hits.height());
        self.hits.as_mut_slice().copy_from_slice(hits.as_slice());
        for &(pos, cell) in cells {
            self.fog.set(pos.x, pos.y, pos.z, cell);
        }
    }

    pub fn update(
        &mut self,
        mut state: Box<BotTickState>,
        observe: impl FnOnce(&mut Self, &BotTickState),
    ) {
        if let Some(old) = self.state.as_mut() {
            if old.dimension != state.dimension {
                self.fog.clear();
            }
            // Inventory is sent only on change. Zero without a payload is also
            // what an unsubscribed profile sends; never infer an empty inventory.
            if state.inventory.is_none()
                && state.inventory_hash != 0
                && old.inventory_hash == state.inventory_hash
            {
                state.inventory = old.inventory.take();
            }
        }
        observe(self, &state);
        self.visibility.update(&state, &self.hits);
        let pos = BlockPos::from_f64(state.x, state.y, state.z);
        self.fog.record_bot_contact(
            pos.x,
            pos.y,
            pos.z,
            state.on_ground,
            state.in_water,
            state.in_lava,
        );
        self.state = Some(state);
    }
}
