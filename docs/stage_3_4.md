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

### Planner complexity check

`cargo test --locked --release --lib fresh_and_reused_planners -- --ignored --nocapture` runs 100 searches per case and mode on known 17×25 synthetic terrain. Fresh includes constructing a new planner (not cold OS pages); reused retains the grid and heap. Timers exclude teardown, scene setup, DDA and assertions. The test counts current-generation closed nodes outside timing, excluding the uncharged goal, and requires identical plans across runs. No changes to production search logic.

| Scene | Expansions | Fresh p50/p95/p99 µs | Reused p50/p95/p99 µs |
|---|---:|---|---|
| Alternating maze | 285 | 56.20/79.95/98.98 | 39.72/54.53/64.53 |
| Water enabled | 138 | 41.03/56.72/65.62 | 21.98/34.42/45.03 |
| Raised ledge | 30 | 20.25/30.50/43.50 | 4.74/9.60/12.65 |
| Sealed goal, exhausted | 340 | 85.16/95.31/103.83 | 59.68/78.49/83.68 |
| Maze, partial at budget | 32 | 18.73/21.84/32.01 | 4.14/4.16/4.54 |

## 3.4.2 — fault injection

`cargo test --locked --release --lib engine:: -- --nocapture` passed all 14 tests in ten consecutive runs. Debug engine tests and all-target strict Clippy passed. Added:

- Five sessions of 32 concurrent operations on four workers, 99 event batches per bot before states resume, skipped ticks, flooding through teardown, ID reuse and one-slot drained outputs. All 160 operations finalize once. Route lookup now holds the read guard through enqueue so removal cannot split them. The host drains events on a dedicated thread even during RPCs and reset; library callers must drain or drop both bounded output receivers.
- Sixteen bots on four workers lose sight of a recycled floor by the first scan submitted after invalidation, without a mirror update. This does not assert an atomic snapshot during the racing scan.
- A non-reading UDS peer, 4 MiB outbound frame and 100 ms write timeout force transport teardown. After reconnect an injected old-session movement is discarded before the new stop. Notification → reset, re-auth, SHM attach and fresh stop receipt took 0.54–1.00 ms on the local mock peer (excludes detection, retry backoff and resubscription). The writer now checks shutdown even with a continually populated queue. The existing reused-ID test gates the first tick on registration instead of racing it.

## 3.4.3 — worker sizing and diagnostics

`BotManager::worker_stats()` takes independent snapshots, one inbox lock at a time. `litmus-engine --diagnostics` logs them every 10 seconds while attached and on disconnect. Counters and maxima are cumulative across sessions, queue depths instantaneous. Service includes world, actor and bounded output enqueue; latency also includes wait since the latest accepted replacement. `late_states` counts those over 50 ms, not server lag, controller admission, or dropped/replaced ticks. Pending depth excludes work in progress. No metrics exporter, dependency or default worker-count change.

The gated test observed 999 state replacements, one pending state, one priority command, 192 folded batches and three executed ticks. The instrumented 4/128 repeat accounted for all 26,112 inputs including warmups (6,528/worker), no coalescing or late states, peak depth 32, worst service 1.06 ms and worst latency 28.53 ms. Active p50/p95/p99 = 19.43/21.42/23.45 ms. Four of ten admission bursts still exceeded 50 ms. Variation between runs is not evidence of a speedup.

## 3.4.4 — live Fabric checks (2026-12-19)

Disposable local `litmus-mods` `3e64659` archive, Minecraft 1.19.4, Carpet, Java 17, four engine workers, normal 20 TPS target, dedicated socket and SHM. An initial Gradle working-directory override did not take effect: the existing world's lock refused startup. All live interactions used the separate archive, loopback-only server and fresh world. A startup warning about flat generator layers made a manually constructed, force-loaded stone platform the test fixture. No existing server credentials, bots or world used for testing. The disposable server was stopped after verification.

### Repeatable two-bot smoke test

Use only an **empty, disposable** test instance with a flat platform in the Overworld, clear air above it, and no other controllers. In its console: `forceload add -16 -16 31 31`, `fill -12 60 -3 15 60 24 stone`, `fill -12 61 -3 15 65 24 air`. Set `LITMUS_AUTH_TOKEN` securely for that instance and `LITMUS_DISPOSABLE_SOCKET` to its socket, then run:

```sh
cargo test --locked --release --test live_engine two_live_bots_walk_then_reconnect -- --ignored --nocapture
```

[The opt-in test](../tests/live_engine.rs) spawns its own two bots, subscribes, warms ground perception, looks ahead, walks four blocks in parallel, waits, and checks actual server positions. After a deliberate **idle** disconnect it reauthenticates, resubscribes, rejects old handles, completes two fresh waits and verifies despawn. Cleanup on failure is best effort: check the registry if interrupted. Three consecutive runs passed. First run, bots 7/8, epoch 0, execution 3: arrivals at ticks 42952/42962. Reset through both five-tick waits: 351.18/351.47/351.50 ms, including server pacing, excluding retry backoff. Separately the CLI with `--diagnostics` attached two bots and logged 201/200 ticks after 10 seconds, zero coalesced or late states.

### Additional scenario probes and release blockers

Manual probes used the real gateway, a `WorldProvider` recording observations around `SharedWorld::tick_actor`, and console changes. Main navigation fixture: stone top at y=60, feet at y=61, start z=0.5 facing +Z, ground pitch 52° then 18°. Reset routes and reattach between cases. Results are not included in the automated test count.

- **Passed:** one-block ascent and drop (bots 3/4, epoch 0, execution 2, ticks 39715/39706); diagonal arrival (40389). New two-high obstacle at z=3 caused a stop and replan (39839), then arrival at z=6.41 (39872). With a three-high wall and no known detour, bot 6 stopped at z=2.50 with `NoReachablePath` (42041). A separate initial test adding a platform into a previously empty section at y=64 returned `TargetNotVisible`. **Resolved in [Stage 3.5.4](stage_3_5_4.md)**: the server now republishes changed sections that had been reported as empty.
- **Water:** enabled, a two-block-wide, one-deep crossing reached dry land at z=5.26 (40014). Disabled, both depths returned `NoReachablePath` without entry (39979/40159). **Failed deep crossing:** water at y=58..60, z=2..3, solid bottom at y=57. Bot 5 repeatedly sent forward+jump against the exit, failed `ReplanLimitExceeded` at (0.50,58.80,3.70), tick 42193. **Resolved for this crossing in [Stage 3.5.2](stage_3_5_2.md)**: 10/10 successful crossings with the updated server and engine.
- **Reflexes:** damage stopped movement (7276) and scanning (40367), no auto-resume. Open pool: air 80 → 122 and `Recovered` (42390–42408); covered pool: `TimedOut` after 60 ticks (42547–42607). Nether transfer interrupted Wait (7712), return reported `DimensionChanged` (7743); repeated damage signals in the destination make this unsuitable as a clean fog-reset test. Lethal damage interrupted Wait (42662), but Carpet removed the player; same-ID respawn was not established at this revision. **Resolved in [Stage 3.5.3](stage_3_plan.md#353-death-despawn-and-respawn)** with explicit respawn after lethal damage. A declined subscription for a vanished bot exposed inaccurate host attachment accounting: the host now removes declined routes and rejects mismatched replies.
- **Failed active disconnect:** bot 1, epoch 1, execution 9, last observed moving at z=1.83 (7636). No new movement request; after reattachment z=6.98 (7660), then 9.13 (7670); explicit stop, z=10.67 (7680). Session isolation cannot retract already-applied input. At this revision `SessionManager.closeSession` dropped the connection without clearing Carpet controls. **Resolved in [Stage 3.5.1](stage_3_plan.md#351-execution-note)** with a single controller for all bots, no observers, and server-side input release.

The [interactive preview checklist](../examples/vision_preview/README.md#verification) remains separate: fixed versus dynamic comparisons, HUD/fog checks, manual takeover, pause/step and long-session behavior are not certified. No production readiness claim.

## Final verification and self-review

`cargo test --locked --all-targets`: 135 passed, two opt-in tests ignored by default and run separately as described above. `cargo test --locked --doc` (no doctests), `cargo clippy --locked --all-targets -- -D warnings`, release builds of the host and both `engine_bench` and `vision_preview`, CLI help and `vision_preview --demo --once --ascii` passed. Self-review found a timing race in the stalled-reader test: the second push could generate movement before cancellation. The peer now sends both ticks before the RPC reply and the manager drains them before admission. All 14 release engine tests passed three more consecutive runs after the fix. Rust LSP was unavailable; Cargo checks supplied type and lint verification.
