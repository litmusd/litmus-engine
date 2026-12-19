# Stage 3.4 — verification & diagnostics

Scope: measure the worker pool, exercise backpressure and lifecycle faults, choose minimal diagnostics and worker sizing from evidence, then check a disposable Fabric world separately. No controller protocol or new dependencies.

## 3.4.1 — release worker sweep (2026-12-19)

Linux x86-64 KVM, 14 visible CPUs, Rust 1.100.1. Run one configuration per process to avoid carrying allocator history across populations:

```sh
cargo build --locked --release --example engine_bench
for n in 1 8 32 64 128; do target/release/examples/engine_bench 4 "$n" 10; done
for w in 2 8 1; do target/release/examples/engine_bench "$w" 128 10; done
```

One sweep, nearest-rank p50/p95/p99 in ms per **whole population**, 100 unpaced batches per workload. Includes constructing and routing states, `SharedWorld` snapshots of a real demo SHM slab with four entities, actor ticks, output enqueue and `BotManager::sync`. No socket, rendering, changing world or physics. Idle uses the [2.7 pose](runtime_verification.md) after two warmups. Active uses four dry lanes facing different features (water, centre, lava, wall); one initial plan and nine follow ticks per cycle at fixed positions. Check every bot moves every tick, abort before stuck recovery and verify each stop/result. These are short visible goals, **not** worst-case search, obstacle traversal or live TPS.

| Workers | Bots | Idle ms | Active MoveTo ms | >50 ms idle/active | RSS MiB idle → active¹ | Starts + first tick p50 ms (>50 ms / 10) |
|---:|---:|---|---|---|---|---|
| 4 | 1 | 0.59/0.62/0.62 | 0.61/0.63/0.63 | 0/0 | 5 → 7 | 0.65 (0) |
| 4 | 8 | 1.21/1.38/1.52 | 1.24/1.32/1.63 | 0/0 | 14 → 30 | 1.67 (0) |
| 4 | 32 | 4.80/4.89/5.02 | 4.81/5.38/7.79 | 0/0 | 45 → 109 | 15.00 (0) |
| 4 | 64 | 9.58/10.95/11.63 | 9.64/10.38/11.32 | 0/0 | 85 → 213 | 19.78 (0) |
| 4 | 128 | 19.41/21.48/22.35 | 19.49/21.59/25.64 | 0/0 | 167 → 416 | 55.80 (8) |
| 2 | 128 | 37.56/38.46/40.11 | 38.43/39.86/40.56 | 0/0 | 167 → 289 | 61.59 (8) |
| 8 | 128 | 11.15/16.24/16.39 | 13.92/15.99/16.16 | 0/0 | 167 → 423 | 60.63 (8) |
| 1 | 128 | 74.30/75.12/75.54 | 76.26/81.47/84.93 | 100/100 | 167 → 229 | 89.80 (10) |

¹ `/proc/self/status` VmRSS sampled before abort on cycle 10, not peak, allocation size or leak evidence. With four workers/128 bots, cycle 1 was only 169 MiB. Repeated planner construction, page residency and allocator reuse matter; do not extrapolate from the first cycle or idle slope.

The Stage 2.7 sequential 128-bot idle median was 74.13 ms; four workers cut this to 19.41 ms. Keep four as a starting default: two have less headroom and eight do not solve simultaneous starts. The final column **includes serial synchronous command admission** before the first active batch (at 4/128 admission alone was 4.01 ms first, 35.99 ms median). It overlaps the active samples; don't add the columns. Stagger large command bursts in future controllers. Observe queue pressure and actual worker timings rather than treating the batch median as a capacity guarantee.

## 3.4.2 — fault injection

`cargo test --locked --release --lib engine:: -- --nocapture` passed all 14 tests in ten consecutive runs. Debug engine tests and all-target strict Clippy passed. Added:

- Five sessions of 32 concurrent operations on four workers, 99 event batches per bot before states resume, skipped ticks, flooding through teardown, ID reuse and one-slot drained outputs. All 160 operations finalize once. Route lookup now holds the read guard through enqueue so removal cannot split them. The host drains events on a dedicated thread even during RPCs and reset; library callers must drain or drop both bounded output receivers.
- Sixteen bots on four workers lose sight of a recycled floor by the first scan submitted after invalidation, without a mirror update. This does not assert an atomic snapshot during the racing scan.
- A non-reading UDS peer, 4 MiB outbound frame and 100 ms write timeout force transport teardown. After reconnect an injected old-session movement is discarded before the new stop. Notification → reset, re-auth, SHM attach and fresh stop receipt took 0.54–1.00 ms on the local mock peer (excludes detection, retry backoff and resubscription). The writer now checks shutdown even with a continually populated queue. The existing reused-ID test gates the first tick on registration instead of racing it.

## 3.4.3 — worker sizing and diagnostics

`BotManager::worker_stats()` takes independent snapshots, one inbox lock at a time. `litmus-engine --diagnostics` logs them every 10 seconds while attached and on disconnect. Counters and maxima are cumulative across sessions, queue depths instantaneous. Service includes world, actor and bounded output enqueue; latency also includes wait since the latest accepted replacement. `late_states` counts those over 50 ms, not server lag, controller admission, or dropped/replaced ticks. Pending depth excludes work in progress. No metrics exporter, dependency or default worker-count change.

The gated test observed 999 state replacements, one pending state, one priority command, 192 folded batches and three executed ticks. The instrumented 4/128 repeat accounted for all 26,112 inputs including warmups (6,528/worker), no coalescing or late states, peak depth 32, worst service 1.06 ms and worst latency 28.53 ms. Active p50/p95/p99 = 19.43/21.42/23.45 ms. Four of ten admission bursts still exceeded 50 ms. Variation between runs is not evidence of a speedup.
