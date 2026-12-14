//! Current ray hits, independent of the bot's persistent navigation memory.

use std::collections::HashMap;

use super::{BlockFace, HitGrid};
use crate::ipc::proto::v1::BotTickState;
use crate::nav::BlockPos;

/// Reuse one frame per bot. A missing frame is distinct from a scan that hit nothing.
#[derive(Debug, Default)]
pub struct VisibilityFrame {
    source: Option<(u32, u64)>,
    dimension: String,
    // A hit on any face makes the block visible. Only a top hit exposes its floor surface.
    top_seen: HashMap<BlockPos, bool>,
}

impl VisibilityFrame {
    /// Replace, never accumulate, the hits from a scan of `state`.
    pub fn update(&mut self, state: &BotTickState, grid: &HitGrid) {
        self.source = Some((state.bot_id, state.server_tick));
        self.dimension.clone_from(&state.dimension);
        self.top_seen.clear();
        for hit in grid.as_slice().iter().filter(|hit| hit.hit) {
            let block = BlockPos::new(hit.block_x, hit.block_y, hit.block_z);
            *self.top_seen.entry(block).or_default() |= hit.face == BlockFace::PosY;
        }
    }

    pub fn is_current(&self, state: &BotTickState) -> bool {
        self.source == Some((state.bot_id, state.server_tick)) && self.dimension == state.dimension
    }

    pub fn is_visible(&self, block: BlockPos) -> bool {
        self.top_seen.contains_key(&block)
    }

    pub fn is_top_visible(&self, block: BlockPos) -> bool {
        self.top_seen.get(&block).copied().unwrap_or(false)
    }
}
