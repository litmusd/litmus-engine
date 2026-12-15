//! Offline sequential measurements, not a worker throughput test. Run in release mode.
#[path = "support/scene.rs"]
mod scene;

use litmus_engine::ipc::proto::v1::BotTickState;
use litmus_engine::nav::BlockPos;
use litmus_engine::operation::{MoveToPhase, MoveToRequest, ScanPattern, ScanRequest};
use litmus_engine::runtime::{
    Advancement, BotActor, BotId, Observation, OperationRequest, WorldView,
};
use litmus_engine::vision::{
    BlockFace, HitGrid, LocalChunkGrid, NavCell, NavPalette, RayHit, RetinaTable, ShmArena,
    WorldMirror,
};
use std::hint::black_box;
use std::time::Instant;

fn state(id: u32, tick: u64) -> Box<BotTickState> {
    Box::new(BotTickState {
        bot_id: id,
        server_tick: tick,
        dimension: "demo".into(),
        x: 0.5,
        y: 64.0,
        z: 0.5,
        pitch: 18.0,
        is_alive: true,
        on_ground: true,
        health: 20.0,
        air: 300,
        ..Default::default()
    })
}

fn rss() -> String {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|text| {
            let line = text.lines().find(|line| line.starts_with("VmRSS:"))?;
            Some(line.split_whitespace().nth(1)?.to_owned())
        })
        .unwrap_or_else(|| "unavailable".into())
}

fn report(label: &str, mut ns: Vec<u128>) {
    ns.sort_unstable();
    let us = |pct: usize| ns[(ns.len() * pct).div_ceil(100) - 1] as f64 / 1000.0;
    println!(
        "{label:24} n={:5} p50={:9.2} p95={:9.2} p99={:9.2} us",
        ns.len(),
        us(50),
        us(95),
        us(99)
    );
}

fn populations(world: &WorldView<'_>) {
    let mut actors = Vec::with_capacity(128);
    let mut init = Vec::new();
    let mut tick = 0;
    println!("before actors: RSS KiB={}", rss());
    for count in [1, 8, 32, 64, 128] {
        while actors.len() < count {
            let t = Instant::now();
            actors.push(BotActor::new(BotId(actors.len() as u32 + 1)));
            init.push(t.elapsed().as_nanos());
        }
        let mut individual = Vec::new();
        let mut batches = Vec::new();
        for i in 0..102 {
            tick += 1;
            let start = Instant::now();
            for actor in &mut actors {
                let input = state(actor.id().0, tick);
                let t = Instant::now();
                black_box(actor.tick_world(input, world, Advancement::Realtime));
                if i >= 2 {
                    individual.push(t.elapsed().as_nanos());
                }
            }
            if i >= 2 {
                batches.push(start.elapsed().as_nanos());
            }
        }
        report(&format!("{count} actors: idle tick"), individual);
        println!(
            "batch over 50 ms: {}/{}",
            batches.iter().filter(|&&n| n > 50_000_000).count(),
            batches.len()
        );
        report(&format!("{count} actors: whole batch"), batches);
        println!("warm RSS KiB={}", rss());
    }
    report("actor construction", init);
}

fn world_operations(world: &WorldView<'_>) {
    let mut actor = BotActor::new(BotId(1));
    let mut tick = 1;
    let mut ground = state(1, tick);
    ground.pitch = 52.0;
    actor.tick_world(ground, world, Advancement::Realtime);
    tick += 1;
    actor.tick_world(state(1, tick), world, Advancement::Realtime);
    let mut plans = Vec::new();
    let mut follows = Vec::new();
    for _ in 0..200 {
        actor
            .start_operation(
                actor.control_epoch(),
                OperationRequest::MoveTo(MoveToRequest::walking(BlockPos::new(0, 64, 4))),
            )
            .unwrap();
        for samples in [&mut plans, &mut follows] {
            tick += 1;
            let input = state(1, tick);
            let start = Instant::now();
            let out = actor.tick_world(input, world, Advancement::Realtime);
            samples.push(start.elapsed().as_nanos());
            assert!(out.control.unwrap().forward > 0.0);
        }
        actor.abort_control_epoch(actor.control_epoch()).unwrap();
    }
    report("world + initial plan", plans);
    report("world + follow", follows);
    let mut scans = Vec::new();
    let mut reflex = Vec::new();
    for _ in 0..10 {
        actor
            .start_operation(
                actor.control_epoch(),
                OperationRequest::Scan(ScanRequest::new(ScanPattern::Surroundings)),
            )
            .unwrap();
        let mut pose = (0.0, 18.0);
        loop {
            tick += 1;
            let mut s = state(1, tick);
            (s.yaw, s.pitch) = pose;
            let t = Instant::now();
            let out = actor.tick_world(s, world, Advancement::Realtime);
            scans.push(t.elapsed().as_nanos());
            let frame = out.control.unwrap();
            pose = (frame.yaw, frame.pitch);
            if out.result.is_some() {
                assert!(out.scan_summary.is_some());
                break;
            }
        }
        for _ in 0..20 {
            tick += 1;
            let mut s = state(1, tick);
            s.in_water = true;
            s.air = 40;
            let t = Instant::now();
            let out = actor.tick_world(s, world, Advancement::Realtime);
            reflex.push(t.elapsed().as_nanos());
            assert!(out.control.unwrap().jump);
        }
        tick += 1;
        actor.tick_world(state(1, tick), world, Advancement::Realtime);
    }
    report("world + scan", scans);
    report("world + low air", reflex);
}

// Isolate planning from camera cost. A newly observed obstruction forces a detour.
fn navigation() {
    let mut actor = BotActor::new(BotId(1));
    let mut hits = HitGrid::new(1, 1);
    hits.as_mut_slice()[0] = RayHit {
        hit: true,
        block_y: 63,
        block_z: 24,
        face: BlockFace::PosY,
        ..RayHit::miss(32.0)
    };
    let mut cells = Vec::new();
    for x in -2..=2 {
        for z in 0..=24 {
            for (y, cell) in [
                (63, NavCell::Solid),
                (64, NavCell::Passable),
                (65, NavCell::Passable),
            ] {
                cells.push((BlockPos::new(x, y, z), cell));
            }
        }
    }
    let input = |tick| Observation {
        state: state(1, tick),
        hits: &hits,
        cells: &[],
        advancement: Advancement::Realtime,
    };
    actor.tick(Observation {
        cells: &cells,
        ..input(1)
    });
    let mut plan = Vec::with_capacity(2000);
    let mut follow = Vec::with_capacity(2000);
    let mut replan = Vec::with_capacity(2000);
    for i in 0..2000 {
        let tick = 2 + i * 5;
        let obstacle = BlockPos::new(0, 65, 2);
        actor.tick(Observation {
            cells: &[(obstacle, NavCell::Passable)],
            ..input(tick)
        });
        actor
            .start_operation(
                actor.control_epoch(),
                OperationRequest::MoveTo(MoveToRequest::walking(BlockPos::new(0, 64, 24))),
            )
            .unwrap();
        for (step, samples) in [(1, &mut plan), (2, &mut follow), (4, &mut replan)] {
            if step == 4 {
                actor.tick(Observation {
                    cells: &[(obstacle, NavCell::Solid)],
                    ..input(tick + 3)
                });
                assert_eq!(
                    actor.movement_progress().unwrap().phase,
                    MoveToPhase::Replanning
                );
            }
            let obs = input(tick + step);
            let start = Instant::now();
            let out = actor.tick(obs);
            samples.push(start.elapsed().as_nanos());
            assert!(out.control.is_some() && actor.follower().is_some());
        }
        actor.abort_control_epoch(actor.control_epoch()).unwrap();
        if [99, 999, 1999].contains(&i) {
            println!("navigation cycles={} RSS KiB={}", i + 1, rss());
        }
    }
    report("synthetic initial plan", plan);
    report("synthetic follow", follow);
    report("synthetic replan", replan);
    // Keep the measurement footprint constant during the longer stability pass.
    for tick in 10002..=110001 {
        if actor.is_idle() {
            actor
                .start_operation(
                    actor.control_epoch(),
                    OperationRequest::MoveTo(MoveToRequest::walking(BlockPos::new(0, 64, 24))),
                )
                .unwrap();
        }
        black_box(actor.tick(input(tick)));
        if (tick - 10001) % 25000 == 0 {
            println!(
                "stationary navigation ticks={} RSS KiB={}",
                tick - 10001,
                rss()
            );
        }
    }
}

/// Fixed-memory, unpaced single-actor soak. Each 100-tick cycle uses real DDA
/// and scripted state feedback, not a physics simulation. Do not recreate the actor.
fn soak(world: &WorldView<'_>, cycles: u64) {
    use litmus_engine::operation::{InterruptReason, OperationStatus, WaitRequest};
    use litmus_engine::reflex::RecoveryOutcome;
    let mut actor = BotActor::new(BotId(1));
    let mut pose = (0.0, 18.0);
    // Microsecond bins; retain no per-tick records. Touch all pages before sampling RSS.
    let mut bins = vec![0_u64; 50_001];
    black_box(&mut bins).fill(0);
    let mut worst = 0;
    let mut misses = 0;
    let mut total = 0_u128;
    let mut controls = 0;
    let start = Instant::now();
    let mut window = start;
    for cycle in 0..cycles {
        for step in 0..100 {
            let t = Instant::now();
            let mut s = state(1, cycle * 100 + step + 1);
            match step {
                0 => s.pitch = 52.0,
                2 => {
                    actor
                        .start_operation(
                            actor.control_epoch(),
                            OperationRequest::MoveTo(MoveToRequest::walking(BlockPos::new(
                                0, 64, 4,
                            ))),
                        )
                        .unwrap();
                }
                6 => s.health = 18.0,
                8 => {
                    actor
                        .start_operation(
                            actor.control_epoch(),
                            OperationRequest::Scan(ScanRequest::new(ScanPattern::Surroundings)),
                        )
                        .unwrap();
                }
                44 => {
                    actor
                        .start_operation(
                            actor.control_epoch(),
                            OperationRequest::Wait(WaitRequest { ticks: 20 }),
                        )
                        .unwrap();
                }
                70..=79 => {
                    s.in_water = true;
                    s.air = 40;
                }
                _ => {}
            }
            if (8..=39).contains(&step) {
                (s.yaw, s.pitch) = pose;
            }
            let out = actor.tick_world(s, world, Advancement::Realtime);
            let ns = t.elapsed().as_nanos();
            total += ns;
            worst = worst.max(ns);
            misses += u64::from(ns > 50_000_000);
            bins[(ns / 1000).min(50_000) as usize] += 1;
            controls += u64::from(out.control.is_some());
            if (8..=39).contains(&step) {
                let frame = out.control.as_ref().unwrap();
                pose = (frame.yaw, frame.pitch);
            }
            let expected = match step {
                6 => Some(OperationStatus::Interrupted(InterruptReason::DamageTaken)),
                39 | 63 => Some(OperationStatus::Completed),
                _ => None,
            };
            assert_eq!(
                out.result.map(|r| r.status),
                expected,
                "cycle {cycle} step {step}"
            );
            match step {
                2 => assert!(out.control.unwrap().forward > 0.0),
                39 => assert_eq!(out.scan_summary.unwrap().viewpoints_completed, 10),
                70..=79 => assert!(out.control.unwrap().jump),
                80 => assert_eq!(
                    out.reflex_report.unwrap().outcome,
                    RecoveryOutcome::Recovered
                ),
                _ => {}
            }
        }
        if cycle == 0 || (cycle + 1) % 100 == 0 || cycle + 1 == cycles {
            println!(
                "ticks={} elapsed_s={:.3} window_ms={:.1} RSS_KiB={}",
                (cycle + 1) * 100,
                start.elapsed().as_secs_f64(),
                window.elapsed().as_secs_f64() * 1000.0,
                rss()
            );
            window = Instant::now();
        }
    }
    let ticks = cycles * 100;
    let percentile = |p: u64| {
        let mut count = 0;
        bins.iter()
            .position(|n| {
                count += n;
                count >= (ticks * p).div_ceil(1000)
            })
            .unwrap()
    };
    println!(
        "ticks={ticks} controls={controls} misses={misses} mean_us={:.2} p50_us={} p95_us={} p99_us={} p999_us={} max_us={:.2}",
        total as f64 / ticks as f64 / 1000.0,
        percentile(500),
        percentile(950),
        percentile(990),
        percentile(999),
        worst as f64 / 1000.0
    );
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let slab = scene::build_demo_slab()?;
    let arena = ShmArena::open(&slab.path)?;
    let mut mirror = WorldMirror::new();
    mirror.sync_from_arena(&arena);
    let entities = scene::build_demo_entities();
    let world = WorldView {
        terrain: &LocalChunkGrid::snapshot(&mirror, &arena, 0, 0.5, 0.5),
        entities: entities.entities_in("demo"),
        palette: &NavPalette::default(),
        retina: &RetinaTable::default(),
    };
    if let Some(cycles) = std::env::args().nth(1) {
        let cycles = cycles.parse::<u64>()?;
        if !(1..=1_000_000).contains(&cycles) {
            return Err("expected 1..=1000000 soak cycles of 100 ticks".into());
        }
        soak(&world, cycles);
        return Ok(());
    }
    navigation();
    world_operations(&world);
    populations(&world);
    Ok(())
}
