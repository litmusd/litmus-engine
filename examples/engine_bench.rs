//! One worker/population configuration per process so RSS doesn't carry across runs.
#[path = "support/scene.rs"]
mod scene;

use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use litmus_engine::engine::{BotCommand, BotManager, EngineConfig, SharedWorld, StateInput};
use litmus_engine::ipc::proto::v1::{BotTickState, EntitySnapshotBatch, EntityState};
use litmus_engine::nav::BlockPos;
use litmus_engine::operation::{MoveToRequest, OperationStatus};
use litmus_engine::runtime::{Advancement, BotId, OperationRequest};
use litmus_engine::vision::ShmArena;

fn rss_kib() -> String {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            let row = s.lines().find(|line| line.starts_with("VmRSS:"))?;
            Some(row.split_whitespace().nth(1)?.to_owned())
        })
        .unwrap_or_else(|| "unavailable".into())
}

fn report(label: &str, mut samples: Vec<Duration>) {
    samples.sort_unstable();
    let ms = |pct: usize| samples[(samples.len() * pct).div_ceil(100) - 1].as_secs_f64() * 1000.;
    let late = samples
        .iter()
        .filter(|&&t| t > Duration::from_millis(50))
        .count();
    println!(
        "{label} n={} p50/p95/p99_ms={:.3}/{:.3}/{:.3} over_50ms={late}",
        samples.len(),
        ms(50),
        ms(95),
        ms(99)
    );
}

fn lane(id: u32) -> i32 {
    // Look towards water, the centre path, lava and the far wall from dry ground.
    [-4, 0, 4, 9][id as usize % 4]
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() != 3 {
        return Err("usage: engine_bench WORKERS BOTS CYCLES (10 batches per cycle)".into());
    }
    let workers: usize = args[0].parse()?;
    let bots: u32 = args[1].parse()?;
    let cycles: usize = args[2].parse()?;
    if !(1..=64).contains(&workers) || !(1..=256).contains(&bots) || !(1..=1000).contains(&cycles) {
        return Err("expected 1..64 workers, 1..256 bots and 1..1000 cycles".into());
    }
    println!("workers={workers} bots={bots}");
    let slab = scene::build_demo_slab()?;
    let world = Arc::new(SharedWorld::default());
    world.attach_shm(ShmArena::open(&slab.path)?, &["demo".into()]);
    world.ingest_entities(&EntitySnapshotBatch {
        dimension: "demo".into(),
        entities: scene::build_demo_entities()
            .entities_in("demo")
            .iter()
            .map(|e| EntityState {
                entity_id: e.entity_id,
                entity_type: e.entity_type.clone(),
                x: e.pos[0].into(),
                y: e.pos[1].into(),
                z: e.pos[2].into(),
                width: e.width,
                height: e.height,
                health: e.health,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    });
    let (atx, actions) = mpsc::sync_channel(2 * bots as usize);
    let (etx, events) = mpsc::sync_channel(2 * bots as usize);
    let mut manager = BotManager::new(
        EngineConfig {
            workers,
            ..Default::default()
        },
        world,
        atx,
        etx,
    )
    .unwrap();
    let router = manager.router();
    let handles: Vec<_> = (1..=bots)
        .map(|id| manager.add_bot(BotId(id)).unwrap())
        .collect();
    manager.sync();
    let mut tick = 0;
    let mut batch = |varied: bool, pitch: f32| {
        tick += 1;
        let start = Instant::now();
        for bot_id in 1..=bots {
            let x = if varied { lane(bot_id) } else { 0 };
            assert!(router.route_state(StateInput {
                advancement: Advancement::Realtime,
                state: Box::new(BotTickState {
                    bot_id,
                    server_tick: tick,
                    dimension: "demo".into(),
                    x: f64::from(x) + 0.5,
                    y: 64.,
                    z: 0.5,
                    pitch,
                    is_alive: true,
                    on_ground: true,
                    health: 20.,
                    air: 300,
                    ..Default::default()
                }),
            }));
        }
        manager.sync();
        start.elapsed()
    };
    batch(false, 18.);
    batch(false, 18.);
    report(
        "idle",
        (0..10 * cycles).map(|_| batch(false, 18.)).collect(),
    );
    println!("idle_rss_kib={}", rss_kib());
    batch(true, 52.);
    batch(true, 18.);
    assert!(actions.try_recv().is_err() && events.try_recv().is_err());
    let mut admission = Vec::new();
    let mut active = Vec::new();
    let mut burst = Vec::new();
    let mut epochs: Vec<_> = handles
        .iter()
        .map(|h| manager.query_epoch(h.bot_id).unwrap())
        .collect();
    for cycle in 0..cycles {
        let start = Instant::now();
        for (&handle, &epoch) in handles.iter().zip(&epochs) {
            let target = BlockPos::new(lane(handle.bot_id.0), 64, 4);
            manager
                .send_command(BotCommand::Start {
                    handle,
                    epoch,
                    request: OperationRequest::MoveTo(MoveToRequest::walking(target)),
                })
                .unwrap();
        }
        admission.push(start.elapsed());
        // Restart before the stuck detector fires: no physics feedback in this scene.
        for step in 0..10 {
            let elapsed = batch(true, 18.);
            if step == 0 {
                burst.push(start.elapsed());
            }
            active.push(elapsed);
            let mut ids: Vec<_> = actions
                .try_iter()
                .map(|out| {
                    assert!(out.frame.forward > 0.);
                    out.frame.bot_id
                })
                .collect();
            ids.sort_unstable();
            assert!(ids.into_iter().eq(1..=bots));
            assert!(events.try_recv().is_err());
        }
        if cycle == 0 || cycle + 1 == cycles {
            println!("cycle={} active_rss_kib={}", cycle + 1, rss_kib());
        }
        for (&handle, epoch) in handles.iter().zip(&mut epochs) {
            manager
                .send_command(BotCommand::Abort {
                    handle,
                    epoch: *epoch,
                })
                .unwrap();
            let ev = events.try_recv().unwrap();
            assert_eq!(ev.bot_id, handle.bot_id);
            assert_eq!(ev.result.unwrap().status, OperationStatus::Cancelled);
            *epoch = ev.control_epoch;
            assert_eq!(actions.try_recv().unwrap().frame.forward, 0.);
        }
    }
    println!(
        "first_admission_ms={:.3}",
        admission[0].as_secs_f64() * 1000.
    );
    report("serial_admission", admission);
    report("admission_plus_first_tick", burst);
    report("active", active);
    let stats = manager.worker_stats();
    assert_eq!(
        stats.iter().map(|s| s.ticks).sum::<u64>(),
        u64::from(bots) * (4 + 20 * cycles as u64)
    );
    for (idx, worker) in stats.iter().enumerate() {
        assert_eq!(worker.coalesced_states, 0);
        println!("worker={idx} {worker:?}");
    }
    manager.shutdown();
    Ok(())
}
