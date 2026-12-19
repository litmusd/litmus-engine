use std::collections::HashMap;
use std::sync::RwLock;

use crate::ipc::proto::v1;
use crate::runtime::{Advancement, BotActor, RuntimeOutput, WorldView};
use crate::vision::{
    EntityMirror, IngestReport, LocalChunkGrid, NavPalette, RetinaTable, ShmArena, ShmSectionRef,
    WorldMirror,
};

use super::WorldProvider;

#[derive(Default)]
struct WorldState {
    arena: Option<ShmArena>,
    terrain: WorldMirror,
    entities: EntityMirror,
    palette: NavPalette,
    dim_ids: HashMap<String, u32>,
}

/// Concurrent read-only world backing for worker threads over the existing zero-copy
/// `ShmArena`, `WorldMirror`, `EntityMirror`, `NavPalette`, and `RetinaTable`.
pub struct SharedWorld {
    state: RwLock<WorldState>,
    retina: RetinaTable,
}

impl Default for SharedWorld {
    fn default() -> Self {
        Self::new(RetinaTable::default())
    }
}

impl SharedWorld {
    pub fn new(retina: RetinaTable) -> Self {
        Self {
            state: RwLock::new(WorldState::default()),
            retina,
        }
    }

    /// Attaches a verified `ShmArena` and dimension table (e.g. from `AuthResponse`),
    /// clearing any previous session's terrain and entity state.
    pub fn attach_shm(&self, arena: ShmArena, dimensions: &[String]) {
        let mut guard = self.state.write().expect("shared world poisoned");
        guard.terrain = WorldMirror::new();
        guard.terrain.sync_from_arena(&arena);
        guard.entities.clear();
        guard.dim_ids.clear();
        for (idx, name) in dimensions.iter().enumerate() {
            guard.dim_ids.insert(name.clone(), idx as u32);
        }
        guard.arena = Some(arena);
    }

    /// Detaches the SHM arena and clears terrain/entities (called on disconnect).
    pub fn clear(&self) {
        let mut guard = self.state.write().expect("shared world poisoned");
        guard.arena = None;
        guard.terrain = WorldMirror::new();
        guard.entities.clear();
        guard.dim_ids.clear();
    }

    pub fn ingest_shm_batch(&self, batch: &v1::ShmSectionBatch) -> Option<IngestReport> {
        let refs: Vec<ShmSectionRef> = batch.sections.iter().map(Into::into).collect();
        self.ingest_shm_refs(&refs)
    }

    pub fn ingest_shm_refs(&self, refs: &[ShmSectionRef]) -> Option<IngestReport> {
        let mut guard = self.state.write().expect("shared world poisoned");
        let WorldState { arena, terrain, .. } = &mut *guard;
        let arena = arena.as_ref()?;
        Some(terrain.ingest_shm_batch(arena, refs))
    }

    pub fn ingest_entities(&self, batch: &v1::EntitySnapshotBatch) {
        let mut guard = self.state.write().expect("shared world poisoned");
        guard.entities.ingest_batch(batch);
    }

    pub fn apply_palette(&self, sync: &v1::PaletteSync) {
        let palette = NavPalette::from_proto(sync);
        let mut guard = self.state.write().expect("shared world poisoned");
        guard.palette = palette;
    }
}

impl WorldProvider for SharedWorld {
    fn tick_actor(
        &self,
        actor: &mut BotActor,
        state: Box<v1::BotTickState>,
        advancement: Advancement,
    ) -> RuntimeOutput {
        let guard = self.state.read().expect("shared world poisoned");
        let Some(arena) = guard.arena.as_ref() else {
            return RuntimeOutput::default();
        };
        let Some(&dim_id) = guard.dim_ids.get(&state.dimension) else {
            return RuntimeOutput::default();
        };
        let terrain = LocalChunkGrid::snapshot(
            &guard.terrain,
            arena,
            dim_id,
            state.x as f32,
            state.z as f32,
        );
        let entities = guard.entities.entities_in(&state.dimension);
        let world = WorldView {
            terrain: &terrain,
            entities,
            palette: &guard.palette,
            retina: &self.retina,
        };
        actor.tick_world(state, &world, advancement)
    }
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::{SystemTime, UNIX_EPOCH};

    use memmap2::MmapMut;

    use super::*;
    use crate::engine::{
        BotCommand, BotManager, CommandError, CommandReply, EngineConfig, StateInput,
    };
    use crate::nav::BlockPos;
    use crate::operation::{MoveToRequest, OperationRejection, OperationStatus};
    use crate::runtime::{BotId, OperationRequest, StartError};
    use crate::vision::{
        FLAG_UNMAPPED, HEADER_SIZE, LIGHT_PLANE_BYTES, MASK_PLANE_BYTES, META_STRIDE, SHM_MAGIC,
        SHM_VERSION, SLOT_STRIDE, STATE_ID_PLANE_BYTES, SectionKey, SemanticFlags,
        ShmArenaDescriptor, local_index,
    };

    struct TestShmSlab {
        path: PathBuf,
        mmap: MmapMut,
        meta_offset: usize,
        masks_offset: usize,
        state_ids_offset: usize,
        total_bytes: usize,
        slot_count: u32,
    }

    impl Drop for TestShmSlab {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    impl TestShmSlab {
        fn create(label: &str, slot_count: u32) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "litmus_engine_world_{label}_{}_{}_{}.shm",
                std::process::id(),
                nanos,
                id
            ));
            let slots = slot_count as usize;
            let meta_offset = HEADER_SIZE;
            let masks_offset =
                (meta_offset + slots * META_STRIDE).div_ceil(HEADER_SIZE) * HEADER_SIZE;
            let state_ids_offset = masks_offset + slots * MASK_PLANE_BYTES;
            let sky_light_offset = state_ids_offset + slots * STATE_ID_PLANE_BYTES;
            let block_light_offset = sky_light_offset + slots * LIGHT_PLANE_BYTES;
            let total_bytes = block_light_offset + slots * LIGHT_PLANE_BYTES;

            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            file.set_len(total_bytes as u64).unwrap();

            let mut mmap = unsafe { MmapMut::map_mut(&file).unwrap() };
            mmap[0..8].copy_from_slice(&SHM_MAGIC.to_le_bytes());
            mmap[8..12].copy_from_slice(&SHM_VERSION.to_le_bytes());
            mmap[12..16].copy_from_slice(&slot_count.to_le_bytes());
            mmap[16..20].copy_from_slice(&(SLOT_STRIDE as u32).to_le_bytes());
            mmap[20..24].copy_from_slice(&(META_STRIDE as u32).to_le_bytes());
            mmap[24..32].copy_from_slice(&(meta_offset as u64).to_le_bytes());
            mmap[32..40].copy_from_slice(&(masks_offset as u64).to_le_bytes());
            mmap[56..64].copy_from_slice(&(masks_offset as u64).to_le_bytes());
            mmap[64..72].copy_from_slice(&(state_ids_offset as u64).to_le_bytes());
            mmap[72..80].copy_from_slice(&(sky_light_offset as u64).to_le_bytes());
            mmap[80..88].copy_from_slice(&(block_light_offset as u64).to_le_bytes());

            Self {
                path,
                mmap,
                meta_offset,
                masks_offset,
                state_ids_offset,
                total_bytes,
                slot_count,
            }
        }

        fn open_arena(&self) -> ShmArena {
            ShmArena::open_verified(&ShmArenaDescriptor {
                path: self.path.clone(),
                size_bytes: self.total_bytes as u64,
                meta_offset: self.meta_offset as u64,
                data_offset: self.masks_offset as u64,
                slot_count: self.slot_count,
                slot_stride: SLOT_STRIDE as u32,
            })
            .unwrap()
        }

        fn write_solid_floor_slot(
            &mut self,
            slot: u32,
            generation: u64,
            key: SectionKey,
            local_y: usize,
        ) {
            assert!(generation > 0 && generation.is_multiple_of(2));
            let meta = self.meta_offset + (slot as usize) * META_STRIDE;
            let mask_base = self.masks_offset + (slot as usize) * MASK_PLANE_BYTES;
            let state_base = self.state_ids_offset + (slot as usize) * STATE_ID_PLANE_BYTES;

            let gen_atom = unsafe { &*(self.mmap.as_ptr().add(meta) as *const AtomicU64) };
            gen_atom.store(generation - 1, Ordering::Release);

            self.mmap[meta + 8..meta + 12].copy_from_slice(&key.dim_id.to_le_bytes());
            self.mmap[meta + 12..meta + 16].copy_from_slice(&key.chunk_x.to_le_bytes());
            self.mmap[meta + 16..meta + 20].copy_from_slice(&key.section_y.to_le_bytes());
            self.mmap[meta + 20..meta + 24].copy_from_slice(&key.chunk_z.to_le_bytes());

            let flags = unsafe { &*(self.mmap.as_ptr().add(meta + 24) as *const AtomicU32) };
            flags.store(0, Ordering::Release);

            let mut count = 0u16;
            for lz in 0..16 {
                for lx in 0..16 {
                    let idx = local_index(lx, local_y, lz);
                    let m =
                        unsafe { &*(self.mmap.as_ptr().add(mask_base + idx) as *const AtomicU8) };
                    m.store(SemanticFlags::SOLID.bits(), Ordering::Relaxed);
                    let s = unsafe {
                        &*(self.mmap.as_ptr().add(state_base + idx * 2) as *const AtomicU16)
                    };
                    s.store(1, Ordering::Relaxed);
                    count += 1;
                }
            }
            let non_empty = unsafe { &*(self.mmap.as_ptr().add(meta + 28) as *const AtomicU16) };
            non_empty.store(count, Ordering::Release);
            gen_atom.store(generation, Ordering::Release);
        }

        fn recycle_slot(&self, slot: u32, new_generation: u64) {
            let meta = self.meta_offset + (slot as usize) * META_STRIDE;
            let flags = unsafe { &*(self.mmap.as_ptr().add(meta + 24) as *const AtomicU32) };
            flags.store(FLAG_UNMAPPED, Ordering::Release);
            let gen_atom = unsafe { &*(self.mmap.as_ptr().add(meta) as *const AtomicU64) };
            gen_atom.store(new_generation, Ordering::Release);
        }
    }

    fn bot_state(bot_id: u32, tick: u64, yaw: f32, pitch: f32) -> StateInput {
        StateInput {
            advancement: Advancement::Realtime,
            state: Box::new(v1::BotTickState {
                bot_id,
                server_tick: tick,
                dimension: "minecraft:overworld".to_string(),
                x: 2.5,
                y: 64.0,
                z: 2.5,
                yaw,
                pitch,
                is_alive: true,
                on_ground: true,
                health: 20.0,
                air: 300,
                ..Default::default()
            }),
        }
    }

    #[test]
    fn shared_world_serves_independent_viewpoints_across_workers() {
        let mut slab = TestShmSlab::create("viewpoints", 4);
        // Solid stone floor at y = 63 (section_y = 3, local_y = 15) in chunk (0, 0).
        slab.write_solid_floor_slot(0, 2, SectionKey::new(0, 0, 3, 0), 15);

        let world = Arc::new(SharedWorld::default());
        world.attach_shm(slab.open_arena(), &["minecraft:overworld".to_string()]);
        world.apply_palette(&v1::PaletteSync {
            palette_hash: 1,
            entries: vec![v1::PaletteEntry {
                state_id: 1,
                block_name: "minecraft:stone".to_string(),
                semantic_mask: SemanticFlags::SOLID.bits() as u32,
            }],
        });

        let (atx, arx) = mpsc::sync_channel(256);
        let (etx, _erx) = mpsc::sync_channel(256);
        let mut mgr = BotManager::new(
            EngineConfig {
                workers: 2,
                max_pending_events_per_bot: 16,
            },
            Arc::clone(&world),
            atx,
            etx,
        )
        .unwrap();
        let router = mgr.router();

        let h1 = mgr.add_bot(BotId(1)).unwrap();
        let h2 = mgr.add_bot(BotId(2)).unwrap();

        // Bot 1 looks down toward +Z (yaw = 0, pitch = 35): sees the floor at (2, 63, 5).
        // Bot 2 looks up into the sky (yaw = 0, pitch = -60): cannot see the floor at (2, 63, 5).
        router.route_state(bot_state(1, 1, 0.0, 35.0));
        router.route_state(bot_state(2, 1, 0.0, -60.0));
        mgr.sync();

        let target = BlockPos::new(2, 64, 5);
        let req = OperationRequest::MoveTo(MoveToRequest::walking(target));

        let e1 = mgr.query_epoch(BotId(1)).unwrap();
        let r1 = mgr.send_command(BotCommand::Start {
            handle: h1,
            epoch: e1,
            request: req,
        });
        assert!(matches!(r1, Ok(CommandReply::Started { .. })));

        let e2 = mgr.query_epoch(BotId(2)).unwrap();
        let r2 = mgr.send_command(BotCommand::Start {
            handle: h2,
            epoch: e2,
            request: req,
        });
        assert_eq!(
            r2,
            Err(CommandError::Start(StartError::Rejected(
                OperationRejection::TargetNotVisible
            )))
        );

        // Next tick on Bot 1 emits movement while Bot 2 stays idle.
        router.route_state(bot_state(1, 2, 0.0, 35.0));
        router.route_state(bot_state(2, 2, 0.0, -60.0));
        mgr.sync();
        let mut actions = Vec::new();
        while let Ok(a) = arx.try_recv() {
            actions.push(a);
        }
        assert!(
            actions
                .iter()
                .any(|a| a.frame.bot_id == 1 && a.frame.forward > 0.0)
        );
        assert!(!actions.iter().any(|a| a.frame.bot_id == 2));

        mgr.shutdown();
    }

    #[test]
    fn empty_to_mapped_floor_requires_a_valid_generation_and_a_personal_view() {
        use crate::vision::{FLAG_EMPTY, NavCell};

        let mut slab = TestShmSlab::create("empty_to_mapped", 1);
        let world = SharedWorld::default();
        world.attach_shm(slab.open_arena(), &["minecraft:overworld".into()]);
        let publish = |entry| {
            world
                .ingest_shm_batch(&v1::ShmSectionBatch {
                    sections: vec![entry],
                    ..Default::default()
                })
                .unwrap()
        };
        let empty = v1::ShmSectionEntry {
            section_y: 4,
            slot_index: -1,
            flags: FLAG_EMPTY,
            ..Default::default()
        };
        assert_eq!(publish(empty).empty, 1);
        let mut facing = BotActor::new(BotId(1));
        let mut away = BotActor::new(BotId(2));
        let observe = |actor: &mut BotActor, tick, yaw| {
            let mut input = bot_state(actor.id().0, tick, yaw, 22.);
            input.state.y = 65.;
            input.state.z = -0.5;
            world.tick_actor(actor, input.state, input.advancement);
        };
        let floor = BlockPos::new(2, 64, 4);
        let start = |actor: &mut BotActor| {
            actor.start_operation(
                actor.control_epoch(),
                OperationRequest::MoveTo(MoveToRequest::walking(floor.offset(0, 1, 0))),
            )
        };
        let hidden = Err(StartError::Rejected(OperationRejection::TargetNotVisible));
        observe(&mut facing, 1, 0.);
        observe(&mut away, 1, 180.);
        assert_eq!(start(&mut facing), hidden);
        let remembered = away.perception_debug().unwrap().fog.get(2, 64, 4);

        slab.write_solid_floor_slot(0, 4, SectionKey::new(0, 0, 4, 0), 0);
        let mut mapped = v1::ShmSectionEntry {
            section_y: 4,
            data_offset: slab.masks_offset as u64,
            data_size: MASK_PLANE_BYTES as u32,
            generation: 2,
            ..Default::default()
        };
        assert_eq!(publish(mapped).failures.len(), 1);
        observe(&mut facing, 2, 0.);
        assert_eq!(start(&mut facing), hidden);
        mapped.generation = 4;
        assert_eq!(publish(mapped).mapped, 1);
        assert_eq!(start(&mut facing), hidden); // Publishing alone isn't seeing.
        observe(&mut facing, 3, 0.);
        observe(&mut away, 3, 180.);
        assert_eq!(
            facing.perception_debug().unwrap().fog.get(2, 64, 4),
            NavCell::Solid
        );
        assert_eq!(
            away.perception_debug().unwrap().fog.get(2, 64, 4),
            remembered
        );
        assert_eq!(start(&mut away), hidden);
        start(&mut facing).unwrap();
        observe(&mut away, 4, 0.);
        start(&mut away).unwrap();
    }

    #[test]
    fn recycled_floor_disappears_across_busy_workers_before_unmap_arrives() {
        let mut slab = TestShmSlab::create("busy", 4);
        slab.write_solid_floor_slot(0, 2, SectionKey::new(0, 0, 3, 0), 15);
        let world = Arc::new(SharedWorld::default());
        world.attach_shm(slab.open_arena(), &["minecraft:overworld".into()]);
        let (atx, _actions) = mpsc::sync_channel(64);
        let (etx, _events) = mpsc::sync_channel(64);
        let mut mgr = BotManager::new(EngineConfig::default(), world, atx, etx).unwrap();
        let router = mgr.router();
        let handles: Vec<_> = (1..=16).map(|id| mgr.add_bot(BotId(id)).unwrap()).collect();
        let scan = |tick| {
            for h in &handles {
                assert!(router.route_state(bot_state(h.bot_id.0, tick, 0., 35.)));
            }
        };
        scan(1);
        mgr.sync();
        let start = |h: crate::engine::BotHandle| {
            mgr.send_command(BotCommand::Start {
                handle: h,
                epoch: mgr.query_epoch(h.bot_id).unwrap(),
                request: OperationRequest::MoveTo(MoveToRequest::walking(BlockPos::new(2, 64, 5))),
            })
        };
        for &h in &handles {
            start(h).unwrap();
            mgr.send_command(BotCommand::Abort {
                handle: h,
                epoch: mgr.query_epoch(h.bot_id).unwrap(),
            })
            .unwrap();
        }
        scan(2);
        // The racing tick may legitimately see either generation. No mirror
        // update: every scan submitted *after* recycling must reject the floor.
        slab.recycle_slot(0, 4);
        scan(3);
        mgr.sync();
        for h in handles {
            assert_eq!(
                start(h),
                Err(CommandError::Start(StartError::Rejected(
                    OperationRejection::TargetNotVisible
                )))
            );
        }
    }

    #[test]
    fn recycled_shm_slot_and_detached_world_never_leak_stale_terrain() {
        let mut slab = TestShmSlab::create("recycle", 4);
        let floor_key = SectionKey::new(0, 0, 3, 0);
        slab.write_solid_floor_slot(0, 2, floor_key, 15);

        let world = Arc::new(SharedWorld::default());
        world.attach_shm(slab.open_arena(), &["minecraft:overworld".to_string()]);

        let (atx, _arx) = mpsc::sync_channel(256);
        let (etx, erx) = mpsc::sync_channel(256);
        let mut mgr = BotManager::new(
            EngineConfig {
                workers: 1,
                max_pending_events_per_bot: 16,
            },
            Arc::clone(&world),
            atx,
            etx,
        )
        .unwrap();
        let router = mgr.router();
        let h1 = mgr.add_bot(BotId(1)).unwrap();

        // Recycle slot 0 in SHM *before* WorldMirror receives an unmap batch.
        slab.recycle_slot(0, 4);

        // Bot 1 scans the floor direction; stale generation must be skipped (no hits).
        router.route_state(bot_state(1, 1, 0.0, 35.0));
        mgr.sync();
        let epoch = mgr.query_epoch(BotId(1)).unwrap();
        let res = mgr.send_command(BotCommand::Start {
            handle: h1,
            epoch,
            request: OperationRequest::MoveTo(MoveToRequest::walking(BlockPos::new(2, 64, 5))),
        });
        assert_eq!(
            res,
            Err(CommandError::Start(StartError::Rejected(
                OperationRejection::TargetNotVisible
            )))
        );

        // Detaching SHM fails closed cleanly without panicking or completing operations.
        world.clear();
        router.route_state(bot_state(1, 2, 0.0, 35.0));
        mgr.sync();
        assert!(erx.try_recv().is_err());

        // Re-attaching a live slot allows normal admission again.
        slab.write_solid_floor_slot(0, 6, floor_key, 15);
        world.attach_shm(slab.open_arena(), &["minecraft:overworld".to_string()]);
        router.route_state(bot_state(1, 3, 0.0, 35.0));
        mgr.sync();
        let res = mgr.send_command(BotCommand::Start {
            handle: h1,
            epoch,
            request: OperationRequest::MoveTo(MoveToRequest::walking(BlockPos::new(2, 64, 5))),
        });
        assert!(matches!(res, Ok(CommandReply::Started { .. })));

        mgr.shutdown();
        let ev = erx.try_recv().unwrap();
        assert_eq!(
            ev.result.unwrap().status,
            OperationStatus::Interrupted(crate::operation::InterruptReason::ControllerStop)
        );
    }
}
