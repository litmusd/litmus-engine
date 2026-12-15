//! Shared offline scene for the camera preview and runtime measurements.
use litmus_engine::vision::{
    EntityCategory, EntityMirror, HEADER_SIZE, LIGHT_PLANE_BYTES, MASK_PLANE_BYTES, META_STRIDE,
    SHM_MAGIC, SHM_VERSION, SLOT_STRIDE, STATE_ID_PLANE_BYTES, SectionKey, SemanticFlags,
    TrackedEntity, local_index,
};
use memmap2::MmapMut;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, fs::OpenOptions, io, path::PathBuf};
pub struct DemoSlab {
    pub path: PathBuf,
    _mmap: MmapMut,
}

impl Drop for DemoSlab {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub fn build_demo_slab() -> io::Result<DemoSlab> {
    let slot_count = 64u32;
    let slots = slot_count as usize;
    let meta_offset = HEADER_SIZE;
    let masks_offset = (meta_offset + slots * META_STRIDE + HEADER_SIZE - 1) & !(HEADER_SIZE - 1);
    let state_ids_offset = masks_offset + slots * MASK_PLANE_BYTES;
    let sky_light_offset = state_ids_offset + slots * STATE_ID_PLANE_BYTES;
    let block_light_offset = sky_light_offset + slots * LIGHT_PLANE_BYTES;
    let total_bytes = block_light_offset + slots * LIGHT_PLANE_BYTES;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = env::temp_dir().join(format!(
        "litmus_vision_demo_{}_{}.shm",
        std::process::id(),
        nanos
    ));
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(&path)?;
    file.set_len(total_bytes as u64)?;
    let mut mmap = unsafe { MmapMut::map_mut(&file)? };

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

    let mut active: HashMap<SectionKey, u32> = HashMap::new();
    let mut free: VecDeque<u32> = (0..slot_count).collect();

    let mut set_block = |x: i32, y: i32, z: i32, state_id: u16, mask: u8| {
        let key = SectionKey::new(0, x >> 4, y >> 4, z >> 4);
        let slot = if let Some(&s) = active.get(&key) {
            s
        } else {
            let s = free.pop_front().expect("demo slab slot available");
            let meta_off = meta_offset + (s as usize) * META_STRIDE;
            mmap[meta_off + 8..meta_off + 12].copy_from_slice(&0u32.to_le_bytes());
            mmap[meta_off + 12..meta_off + 16].copy_from_slice(&key.chunk_x.to_le_bytes());
            mmap[meta_off + 16..meta_off + 20].copy_from_slice(&key.section_y.to_le_bytes());
            mmap[meta_off + 20..meta_off + 24].copy_from_slice(&key.chunk_z.to_le_bytes());
            unsafe {
                (*(mmap.as_ptr().add(meta_off + 24) as *const AtomicU32))
                    .store(0, Ordering::Release);
                (*(mmap.as_ptr().add(meta_off + 28) as *const AtomicU16))
                    .store(0, Ordering::Release);
                (*(mmap.as_ptr().add(meta_off) as *const AtomicU64))
                    .store(2u64.to_le(), Ordering::Release);
            }
            active.insert(key, s);
            s
        };
        let s = slot as usize;
        let idx = local_index((x & 15) as usize, (y & 15) as usize, (z & 15) as usize);
        let state_off = state_ids_offset + s * STATE_ID_PLANE_BYTES + idx * 2;
        let mask_off = masks_offset + s * MASK_PLANE_BYTES + idx;
        let meta_off = meta_offset + s * META_STRIDE;
        unsafe {
            let state_ptr = mmap.as_ptr().add(state_off) as *const AtomicU16;
            let prev = u16::from_le((*state_ptr).load(Ordering::Relaxed));
            (*state_ptr).store(state_id.to_le(), Ordering::Release);
            (*(mmap.as_ptr().add(mask_off) as *const AtomicU8)).store(mask, Ordering::Release);
            let cnt_ptr = mmap.as_ptr().add(meta_off + 28) as *const AtomicU16;
            let cnt = u16::from_le((*cnt_ptr).load(Ordering::Relaxed));
            if prev == 0 && state_id != 0 {
                (*cnt_ptr).store((cnt + 1).to_le(), Ordering::Release);
            }
        }
    };

    for x in -14..=14 {
        for z in -2..=24 {
            set_block(x, 63, z, 1, SemanticFlags::SOLID.bits());
        }
    }
    for x in -7..=-3 {
        for z in 5..=10 {
            set_block(x, 63, z, 2, SemanticFlags::LIQUID.bits());
        }
    }
    for x in 3..=7 {
        for z in 6..=10 {
            set_block(
                x,
                63,
                z,
                3,
                SemanticFlags::LIQUID.bits() | SemanticFlags::HAZARDOUS.bits(),
            );
        }
    }
    for y in 64..=69 {
        set_block(-4, y, 14, 4, SemanticFlags::SOLID.bits());
        set_block(4, y, 14, 4, SemanticFlags::SOLID.bits());
    }
    for x in -4..=4 {
        set_block(x, 70, 14, 4, SemanticFlags::SOLID.bits());
    }
    for x in -10..=10 {
        for y in 64..=68 {
            set_block(x, y, 22, 5, SemanticFlags::SOLID.bits());
        }
    }
    set_block(
        0,
        64,
        7,
        10,
        SemanticFlags::SOLID.bits() | SemanticFlags::INTERACTABLE.bits(),
    );

    Ok(DemoSlab { path, _mmap: mmap })
}

pub fn build_demo_entities() -> EntityMirror {
    let mut mirror = EntityMirror::new();
    let dim = "demo";
    let samples = [
        (1, "minecraft:zombie", [0.5, 64.0, 14.5], 0.6, 1.95),
        (2, "minecraft:cow", [-4.0, 64.0, 11.5], 0.9, 1.4),
        (3, "minecraft:item", [1.3, 64.0, 7.5], 0.25, 0.25),
        // Occluded behind the back wall at z = 22 until you fly over it.
        (4, "minecraft:skeleton", [0.0, 64.0, 24.0], 0.6, 1.99),
    ];
    for (id, ty, pos, width, height) in samples {
        mirror.upsert(
            dim,
            TrackedEntity {
                entity_id: id,
                category: EntityCategory::from_entity_type(ty),
                entity_type: ty.to_string(),
                pos,
                vel: [0.0; 3],
                yaw: 0.0,
                pitch: 0.0,
                health: 20.0,
                width,
                height,
                held_item: String::new(),
                last_seen_tick: 0,
            },
        );
    }
    mirror
}
