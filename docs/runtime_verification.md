# Stage 2.7 — offline runtime baseline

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

## Review and remaining risks

- `BotActor` passes a compile-time `Send` check. It owns mutable perception and execution state; tick calls borrow world data and perform no socket I/O. The caller still supplies valid mappings and correctly scoped world views.
- The reflex detector queues ordered event signals until applicable observations arrive. If states stall indefinitely, the queue has no intrinsic cap. Stage 3 must bound ingress and handle stalled streams explicitly, not silently discard critical events. The RSS loop does not test this case.
- Epochs are local to one actor lifetime. The supervisor must invalidate old session inputs when recreating an actor. A disconnected engine cannot send a stop.
- Live verification is pending: use the [manual checklist](../examples/vision_preview/README.md#verification) for physics, timing, controls and session stability. Offline passage does not establish live readiness.
