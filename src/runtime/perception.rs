use super::{ObservedEntity, PerceptionDebug, WorldView};
use crate::ipc::bot_eye_height;
use crate::ipc::proto::v1::BotTickState;
use crate::nav::BlockPos;
use crate::vision::{
    CameraBasis, EntityVisionParams, FogOfWar, FogRayVisitor, HitGrid, NavCell, RayHit,
    SemanticFlags, VisibilityFrame, WorldRayBuffer, entity::scan_entities_with_source,
    scan_retina_with_visitor,
};

#[derive(Default)]
pub(super) struct BotPerception {
    pub state: Option<Box<BotTickState>>,
    pub fog: FogOfWar,
    pub visibility: VisibilityFrame,
    pub entities: Vec<ObservedEntity>,
    max_dist: f32,
    rays: WorldRayBuffer,
    hits: HitGrid,
}

impl BotPerception {
    pub fn new(max_dist: f32) -> Self {
        assert!(
            max_dist.is_finite() && max_dist > 0.0,
            "invalid scan distance"
        );
        Self {
            max_dist,
            ..Default::default()
        }
    }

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
        self.entities.clear();
    }

    pub fn inject(&mut self, hits: &HitGrid, cells: &[(BlockPos, NavCell)]) {
        self.entities.clear();
        self.hits.resize(hits.width(), hits.height());
        self.hits.as_mut_slice().copy_from_slice(hits.as_slice());
        for &(pos, cell) in cells {
            self.fog.set(pos.x, pos.y, pos.z, cell);
        }
    }

    pub fn scan(&mut self, state: &BotTickState, world: &WorldView<'_>) {
        let origin = [
            state.x as f32,
            state.y as f32 + bot_eye_height(&state.pose, state.is_sneaking),
            state.z as f32,
        ];
        let mask = SemanticFlags::from_bits(
            SemanticFlags::SOLID.bits()
                | SemanticFlags::LIQUID.bits()
                | SemanticFlags::HAZARDOUS.bits()
                | SemanticFlags::INTERACTABLE.bits()
                | SemanticFlags::CLIMBABLE.bits(),
        );
        scan_retina_with_visitor(
            world.terrain,
            origin,
            state.yaw,
            state.pitch,
            self.max_dist,
            mask,
            world.retina,
            &mut self.rays,
            &mut self.hits,
            &mut FogRayVisitor::new(&mut self.fog, world.palette),
        );

        let (fov_x_deg, fov_y_deg) = world.retina.fov_degrees();
        let params = EntityVisionParams {
            fov_x_deg,
            fov_y_deg,
            max_dist: self.max_dist,
            self_entity_id: (state.entity_id != 0).then_some(state.entity_id),
            ..Default::default()
        };
        scan_entities_with_source(
            world
                .entities
                .iter()
                .filter(|e| e.last_seen_tick <= state.server_tick),
            world.terrain,
            origin,
            &CameraBasis::from_mc_degrees(state.yaw, state.pitch),
            &params,
            &mut self.entities,
            |source_tick, entity| ObservedEntity {
                source_tick,
                entity,
            },
        );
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
        if !state.is_alive {
            // Keep remembered terrain, not a live view or inventory from the old life.
            // The preview still needs an addressable centre pixel on a dead first tick.
            state.inventory = None;
            state.inventory_hash = 0;
            state.raycast = None;
            self.entities.clear();
            self.visibility = VisibilityFrame::default();
            if self.hits.as_slice().is_empty() {
                self.hits.resize(1, 1);
            }
            self.hits.as_mut_slice().fill(RayHit::miss(self.max_dist));
            self.state = Some(state);
            return;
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
