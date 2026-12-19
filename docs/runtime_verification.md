# Stage 2.7 — offline runtime baseline

Historical snapshot. See [Stage 3.4](stage_3_4.md) for the concurrent sweep, planner measurements, event ingress and disconnect tests, live Fabric results and remaining blockers.

2026-12-15, Rust 1.100.1, Linux. Actor implementation at `6c1639b`. No live server or worker pool was exercised. This is a measurement of the current checkout on one host, not a capacity guarantee.

## Correctness

`cargo test --locked --all-targets` passed 120 tests (118 existing and two new replay tests). `cargo test --locked --release --test runtime_scenarios` also passed. Doc tests, Clippy with warnings denied, release preview build and both offline preview renderers passed.

`tests/runtime_scenarios.rs` drives the public API. The scripted sequence checks damage, recovery escalation, wait completion across a freeze and a single step, reset, stale decisions and cancellation. Three fixed seeds (17, 88, 501) each generate 4,096 actions plus initialization and final reset. The runner compares isolated and rotating interleaved schedules, per input, including controls, results, progress, epoch, active ID and selected perception fields. It checks execution accounting, finite controls, sticky releases and bot ownership. These are serial schedules, not race detection. The independent offline SHM tests cover real scans, shared terrain and transient sightings. No new runtime correctness failure was reproduced.

## Release timings

Run `cargo run --locked --release --example runtime_bench`. One sample run, nearest-rank percentiles, no pass/fail time thresholds. World ticks use the shared preview demo scene, four entity candidates, 120×60 rays and 64-block range. Individual samples exclude input construction. The navigation-only synthetic case uses a 24-block corridor with a forced detour, not a worst-case planner search. Movement is not simulated; scan commands feed the next observed camera pose.

| Workload | Samples | p50 µs | p95 µs | p99 µs |
|---|---:|---:|---:|---:|
| Actor construction | 128 | 147.86 | 340.50 | 350.19 |
| Idle world tick, one actor | 100 | 560.48 | 577.84 | 613.92 |
| World + first MoveTo tick | 200 | 590.36 | 920.56 | 972.66 |
| World + follow | 200 | 586.67 | 875.07 | 962.75 |
| World + surroundings scan | 320 | 577.51 | 748.03 | 762.26 |
| World + low air | 200 | 567.58 | 584.14 | 614.46 |
| Synthetic initial plan | 2,000 | 4.55 | 6.88 | 10.66 |
| Synthetic follow | 2,000 | 0.20 | 0.35 | 1.04 |
| Synthetic replan | 2,000 | 4.28 | 5.04 | 7.42 |

Each batch advances every idle actor sequentially against the same scene and pose. Two warm-ups, then 100 batches per population. Includes input setup and measurement overhead, excludes IPC, rendering and world updates.

| Actors | p50 ms | p95 ms | p99 ms | Warm process RSS KiB |
|---:|---:|---:|---:|---:|
| 1 | 0.56 | 0.58 | 0.61 | 7,800 |
| 8 | 4.57 | 4.66 | 4.78 | 14,100 |
| 32 | 18.22 | 18.45 | 18.69 | 45,212 |
| 64 | 36.72 | 37.29 | 37.71 | 86,704 |
| 128 | 73.70 | 74.17 | 74.29 | 169,676 |

The 128-actor batch exceeds the 50 ms budget at 20 TPS. Measure per-worker tail latency with varied scenes before sizing a pool. Warm RSS grew by approximately 1.27 MiB per additional actor from 64 to 128, including allocator and benchmark overhead. In a separate synthetic fixed-position navigation loop, process RSS was 6,688 KiB at 25k, 50k, 75k and 100k ticks. This does not rule out leaks under other workloads.

## Repeat measurements and single-actor soak

Run `cargo build --locked --release --example runtime_bench`, then invoke `target/release/examples/runtime_bench` for the population sweep or `target/release/examples/runtime_bench 2000` for 2,000 cycles of 100 ticks. The cycle count is configurable. Time the executable directly to exclude Cargo. On Linux `/usr/bin/time -v` can collect process CPU and peak RSS; the example samples process RSS during execution.

Three consecutive processes on the same Linux x86-64 host, Rust 1.100.1, release build at `cfdda6e`: wall times 14.370, 14.607 and 14.350 s. Median trial wall time 14.37 s, median CPU time 14.30 s. Each trial included the synthetic navigation loop, world workloads and the complete population sweep. Values below are medians of the three per-run percentiles, not pooled percentiles.

| Actors | Batch p50 ms | Batch p95 ms | Batch p99 ms | Range of p50 ms | Warm process RSS MiB |
|---:|---:|---:|---:|---:|---:|
| 1 | 0.565 | 0.583 | 0.592 | 0.558–0.572 | 7.70 |
| 8 | 4.545 | 4.604 | 4.652 | 4.540–4.623 | 13.85 |
| 32 | 18.203 | 18.343 | 18.488 | 18.200–18.500 | 44.23 |
| 64 | 36.789 | 37.685 | 38.895 | 36.747–37.366 | 84.75 |
| 128 | 74.127 | 74.839 | 76.879 | 74.012–75.340 | 165.78 |

The original baseline and repeat medians differ by less than 1% at all five populations. The incremental 64→128 RSS slope was 1.27 MiB/actor. This includes benchmark storage and allocator overhead. The single-actor row here is measured after other workloads in the same process, not the standalone soak. Median world tick p50s were 574.45 µs for initial planning, 570.15 µs for following, 579.55 µs for scanning and 562.41 µs for low air. Synthetic navigation p50s were 4.55, 0.20 and 4.29 µs for plan, follow and replan. Each process had constant RSS across its four synthetic 25k–100k tick checkpoints.

The standalone soak runs a single actor without resets, alternating short movement requests interrupted by damage, full surroundings scans with pose feedback, 20-tick waits, low-air recovery and idle ticks. Every tick performs the real offline world scan. The harness verifies terminal status and timing, scan completion, initial movement and recovery. It times input construction, command admission and `tick_world`, excluding output assertions. Percentiles use fixed 1 µs bins capped at 50 ms; max and over-budget counts use raw durations. A tick over 50 ms is a compute-budget overrun, not a measurement of server scheduling. The actor stays at a fixed location. No real-time pacing, live Minecraft, network I/O or rendering is included.

### Soak results

2,000 cycles, 200,000 ticks, 136,000 control frames. At nominal 20 TPS this represents 2 h 46 min 40 s of simulation in 104.597 s of wall time (~1,912 ticks/s). Process accounting via Python `os.wait4`: 104.171 s user, 0.002 s system, 0 major and 1,101 minor page faults, 798 involuntary context switches. At 20 TPS the measured CPU demand extrapolates to about 1.04% of one core, not including infrastructure.

| Mean | p50 | p95 | p99 | p99.9 | Maximum | Over 50 ms |
|---:|---:|---:|---:|---:|---:|---:|
| 522.84 µs | 548 µs | 686 µs | 735 µs | 802 µs | 1,178.70 µs | 0/200,000 |

RSS was 5,264 KiB at 100 ticks and 7,312 KiB (7.14 MiB) at **every** 10,000-tick checkpoint through 200,000. The OS-reported child high-water mark was 9,952 KiB (9.72 MiB; can include launcher/startup effects). This is the entire process, not an allocation count or leak proof. First 100k ticks: 52.381 s; second 100k: 52.214 s. No sustained slowdown or growth was observed.

A fourth population sweep immediately afterward counted batches exceeding 50 ms: 0/100 each at 1, 8, 32 and 64 actors; 100/100 at 128. This is a sequential compute threshold, not a live TPS result.

## Interpreting navigation time and RAM

The [navigation benchmark](../examples/runtime_bench.rs) times `actor.tick(obs)`, not an entire trip. The synthetic scene is a flat, five-block-wide corridor with a goal 24 blocks away and one forced detour. It supplies a 1×1 hit grid and preloads personal terrain. These are warm, repeated measurements, not live Minecraft latencies.

| Repeat median | Included | Excluded |
| --- | --- | --- |
| Initial plan, 4.55 µs | First execution tick: local search, route reconstruction, follower setup and first action update | `start_operation`, including admission and planner construction |
| Follow, 0.20 µs | One update on the existing route: normally validate three steps and advance one maneuver | Computing a new path, completing the route or simulating movement |
| Replan, 4.29 µs | Next search tick with the existing planner | Earlier tick that observed the obstruction and stopped movement |

The [planner](../src/nav/astar.rs) preallocates 64 × 32 × 64 node slots. Generation tags avoid clearing the full grid on most searches. Slots available are not nodes expanded. This run did not count expansions. A short guided search and [limited follower lookahead](../src/operation/path_follower.rs) explain why these timings are plausible. The small difference between planning and replanning is not evidence that replanning is generally cheaper.

At a hypothetical 4 GHz, 0.20 µs corresponds to 800 cycles and 4.55 µs to 18,200. `Instant` measured elapsed time, not hardware cycles or instructions. Timer overhead matters for the shortest samples. The full-camera runs suggest perception dominates this scene, but subtracting different workloads is not a profiler breakdown.

**The ~1.27 MiB slope is for warmed idle actors.** An active `MoveTo` owns additional search storage. Before sizing workers, measure admission separately, batch short follower updates, count expansions, and compare cold and reused planners on mazes, water, elevation changes, unreachable goals and budget exhaustion. Measure RSS with many simultaneous active planners and varied scenes. Collect hardware counters if available. These are [Stage 3 verification tasks](stage_3_plan.md), not completed experiments.

## Review and remaining risks

- `BotActor` passes a compile-time `Send` check. It owns mutable perception and execution state; tick calls borrow world data and perform no socket I/O. The caller still supplies valid mappings and correctly scoped world views.
- The reflex detector queues ordered event signals until applicable observations arrive. If states stall indefinitely, the queue has no intrinsic cap. Stage 3 must bound ingress and handle stalled streams explicitly, not silently discard critical events. The RSS loop does not test this case.
- Epochs are local to one actor lifetime. The supervisor must invalidate old session inputs when recreating an actor. A disconnected engine cannot send a stop.
- Live verification is pending: use the [manual checklist](../examples/vision_preview/README.md#verification) for physics, timing, controls and session stability. Offline passage does not establish live readiness.
