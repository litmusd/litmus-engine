# Stage 3 — Engine runtime and infrastructure

**Stage 3.1–3.3 implemented; [3.4 findings](stage_3_4.md) recorded; 3.5.1 exclusive control and [3.5.2 swimming](stage_3_5_2.md) verified on Fabric (2026-12-19).** The [handoff](../HANDOFF.md) describes the working single-bot runtime (Stages 1–2) and later stages. The [verification record](runtime_verification.md) distinguishes offline results from pending live checks.

The earlier synchronous 3.1–3.2 prototype in `src/engine/` (`ActorSlot`, `PendingControl`, `Owners`, and the 5-state `Supervisor` FSM) has been replaced by the simpler **Worker Pool + Thin Bot Manager** implementation (`src/engine/{mod,worker,tests}.rs`). Stages 1–2 (`BotActor`, operations, reflexes, vision, navigation, and `vision_preview`) remain unchanged.

The goal is a runnable Rust engine that manages multiple bots against Minecraft without changing the behavior of a single [BotActor](../src/runtime/actor.rs). For identical ordered inputs and world views, a worker must produce the same per-bot results as direct execution.

## Design principles (why we simplified)

The Stage 2.7 measurements show one full-camera tick takes ~0.56 ms. Stage 3.4 supports a four-thread starting default for this host, not a live capacity guarantee: 128 active bots fit the 50 ms budget in offline batches, but simultaneous operation starts plus the first tick frequently exceeded it.

To keep the engine small, readable, and easy to maintain:

- **Validate once at the real boundary:** do not re-check the same routing/identity/tick invariants at every layer down a single call chain.
- **Do not model in-process threads as untrusted distributed nodes:** inserting or removing a `BotActor` in a worker thread's `HashMap` is an infallible local operation (a dead worker thread is a crash, not a retryable per-bot refusal). Avoid two-phase `Creating`/`Removing` handshakes, `StaleReply` checks, and `u64` counter-exhaustion error plumbing.
- **Avoid duplicating `BotActor` state:** `BotActor` already rejects commands before the first observation (`MissingObservation`) and handles idle bots safely while keeping fog and reflexes alive. Drop redundant supervisor states (`AwaitingObservation`, `Suspended`).
- **Build real threads directly:** do not build synchronous mock protocols (such as cross-thread slot borrows for `PendingControl`) that have to be rewritten once workers run on threads.

## Architecture

```text
litmus-server (UDS)
  ├── Reader thread ──► Shared World Mirror (chunks / SHM / palette / entities)
  │                 └──► BotManager (thin routing + CRUD)
  │                        ├──► Worker 0 (Mutex<WorkerInbox> + Condvar) ── HashMap<BotId, BotEntry>
  │                        ├──► Worker 1 (Mutex<WorkerInbox> + Condvar) ── HashMap<BotId, BotEntry>
  │                        └──► ...
  └── Writer thread ◄── bounded outbound channel (BotActionFrame)
                        controller output channel (OperationResult / InterruptionReport)
```

### 1. Worker pool (`N` dedicated `std::thread`s)

- Each worker exclusively owns its assigned actors: `HashMap<BotId, BotEntry>` where `BotEntry` holds `(actor_gen: u64, actor: BotActor)`. No locks on actors, no shared mutable actor handles, and no blocking socket calls in a tick.
- Each worker receives work through a small `Mutex<WorkerInbox> + Condvar` with three lanes:
  1. **Commands (`VecDeque<WorkerCmd>`):** `Add`, `Remove`, `Reset`, `ClearAll`, `Shutdown`, and controller commands (`Start`, `Cancel`, `Abort`). Always drained before state ticks so stops never wait behind queued observations.
  2. **Events (`HashMap<BotId, Vec<BotEventBatch>>`):** ordered per-bot event batches, applied immediately before that bot's next state tick (bounded per bot to prevent unbounded growth if states stall).
  3. **States (`HashMap<BotId, StateInput>`):** overwrite-in-place per `BotId`. This gives O(1) latest-state coalescing and memory strictly bounded by the number of bots. When overwriting an unread state that carried an `inventory` payload with a newer state whose `inventory` is `None` and whose nonzero `inventory_hash` matches, carry the inventory forward.
- On each tick, the worker borrows a read-only `WorldView` from the shared world mirror, advances `BotActor`, pushes any `BotActionFrame` to the outbound writer channel, and emits terminal `OperationResult` / `ScanSummary` / `InterruptionReport` outputs to the controller channel.

### 2. Thin bot manager (supervisor)

- Owns `Vec<WorkerHandle>`, a `HashMap<BotId, usize>` routing map, per-worker bot counts, and a monotonic `u64` counter for `actor_gen` and `session_id`.
- Responsibilities are strictly CRUD, static pool assignment, routing, and lifecycle coordination:
  - `add_bot(bot_id)` → reject duplicate `BotId`, pick the least-loaded worker (lowest index breaks ties), allocate `actor_gen`, record assignment, push `WorkerCmd::Add(bot_id, actor_gen)`.
  - `remove_bot(bot_id)` → remove from routing map, decrement worker load, push `WorkerCmd::Remove(bot_id)` (worker calls `actor.reset()`, emits final result + stop frame, drops actor).
  - `reset_bot(bot_id)` → push `WorkerCmd::Reset(bot_id)`.
  - `route_events` / `route_state` / `send_command` → look up worker index once, push into that worker's inbox.
  - `on_disconnect()` → rotate `session_id` (or drop/recreate the outbound writer channel), clear the routing map, and broadcast `WorkerCmd::ClearAll` to all workers.
  - `shutdown()` → push `WorkerCmd::Shutdown` to every worker and `join()` all threads cleanly.

### 3. Minimal invariants (enforced once)

- **Stale controller commands:** an external controller (future Go L2) has decision latency and may send commands for an old bot instance or pre-reflex state. Tag commands with `(actor_gen, ControlEpoch)` and validate **once** inside the worker right before calling `BotActor`.
- **Stops vs. older movement:** one worker owns each bot and pushes frames into a single FIFO outbound channel. A stop frame emitted on cancel/reset/reflex is naturally enqueued after any earlier movement frame for that bot, so no cross-thread slot re-validation is needed.
- **Cross-session isolation:** connection loss is infrastructure, not `InterruptReason`. Recreating the outbound writer channel on reconnect (or gating the writer thread on `current_session: AtomicU64`) discards any in-flight frames from the old session by construction. Never promise a stop reached Minecraft over a lost connection.
- **Perception isolation:** share terrain backing, palette, and immutable retina tables across workers, borrowing a validated local `WorldView` per tick. Keep fog, visible entities, inventory, and camera buffers private inside each `BotActor`.

### 4. Server I/O (split reader/writer)

- Keep blocking `std::os::unix::net::UnixStream` I/O on two dedicated threads (cloned socket: one reader, one writer) so stalled inbound reads cannot block outgoing stops.
- Preserve the server's tick order: apply `BotEventBatch` and world updates (chunks, block deltas, palette, entities) before routing `BotTickState` to workers.

## Delivery milestones

| Stage | Deliverable | Acceptance criteria |
| --- | --- | --- |
| **3.1 Worker pool & thin bot manager** | Replace `src/engine/` with `BotManager`, `WorkerPool` (`std::thread`), coalescing `WorkerInbox`, and single-boundary `(actor_gen, ControlEpoch)` validation. | Multi-worker replay matches serial [runtime_scenarios](../tests/runtime_scenarios.rs) per bot. Re-adding a `BotId` rejects commands stamped with the old `actor_gen`. Flooding replaceable states bounds memory, preserves damage events, inventory snapshots, and priority stops. `shutdown()` finalizes active ops once and joins all threads. |
| **3.2 Shared world mirror** | Wire existing `src/vision/{world,shm,palette,entity}.rs` behind concurrent read-only views with SHM generation validation for worker threads. | Recycling a section slot during concurrent updates never leaks stale voxel data into perception. Two bots on different workers viewing the same terrain build independent fog and visibility. |
| **3.3 Server gateway, reconnect & engine binary** | Split blocking UDS reader/writer threads, auth/subscription/RPC correlation, disconnect reset + reconnect resync, and replace placeholder [src/main.rs](../src/main.rs) (keep `vision_preview`). | With inbound reads stalled, a stop frame still reaches a writable peer. Disconnect + reconnect with reused `BotId` drops stale frames and waits for fresh state. Drive 2+ bots through a test peer and an authorized test server. |
| **3.4 Verification & diagnostics** | Multi-bot benchmarks (including active `MoveTo` planners and RSS), fault injection, and lightweight counters (worker tick timing, coalesced counts, queue depth) where measurements warrant them. | Record multi-bot p50/p95/p99, overruns, RSS, and reconnect recovery compared against the [Stage 2.7 baseline](runtime_verification.md). Clearly mark any remaining unverified live checks. |

## 3.1 execution note

**Completed offline (2026-12-17).** Replaced the 15-file synchronous `src/engine/` prototype with 3 files: [src/engine/mod.rs](../src/engine/mod.rs) (`BotManager`, `Router`, `WorldProvider`, public message/reply types), [src/engine/worker.rs](../src/engine/worker.rs) (`WorkerInbox`, `spawn_worker`, exclusive `BotActor` ownership), and [src/engine/tests.rs](../src/engine/tests.rs). `add_bot` enqueues `WorkerCmd::Add` (purging any stale leftover inbox data for that bot) before exposing the route; `remove_bot` and `on_disconnect` synchronize on per-worker acks with zero locks held so two workers never simultaneously own the same `BotId`; `send_command` uses a 1-slot oneshot reply in the priority command lane; `WorkerInbox` coalesces `BotTickState` in place with matching-hash inventory carry-forward and folds overflowed event batches by unique `BotEventType`.

**Offline evidence:** `cargo test --locked --all-targets` passed **126 tests** (120 Stage 2.7 baseline + 6 concurrent engine tests covering 1- and 4-worker replay parity, stale `BotHandle`/`ControlEpoch` rejection, gated 1,000-state coalescing with inventory carry-forward + 200-batch event cap + priority `Cancel`, disconnect session rotation, idempotent shutdown, and dropped outbound receivers). Release `engine::` tests, doc tests, all-target Clippy (`-D warnings`), release `vision_preview` build, and `--demo --once --ascii` passed. Synthetic `WorldProvider` only; no live world mirror or socket I/O yet.

## 3.2 execution note

**Completed offline (2026-12-17).** Added [src/engine/world.rs](../src/engine/world.rs) (`SharedWorld`, ~95 lines): wraps the existing zero-copy `ShmArena`, `WorldMirror`, `EntityMirror`, `NavPalette`, and dimension map behind a single `RwLock` plus immutable `RetinaTable`, implementing `WorldProvider` directly via `LocalChunkGrid::snapshot` and `actor.tick_world`. Workers take concurrent read locks and read SHM directly with zero copies; `SectionSlot::view` validates SHM slot generations on every lookup; unattached SHM or unknown dimensions fail closed (`RuntimeOutput::default()`).

**Offline evidence:** `cargo test --locked --all-targets` passed **128 tests** (126 previous + 2 real-SHM tests covering independent bot viewpoints across 2 workers and recycled SHM slots / detached world protection). Release `engine::` tests (8/8) and all-target Clippy (`-D warnings`) passed.

## 3.3 execution note

**Completed offline (2026-12-17).** Added [src/engine/gateway.rs](../src/engine/gateway.rs) (`Gateway`, `GatewayConfig`, `DisconnectReason`, `GatewayError`) and replaced the placeholder [src/main.rs](../src/main.rs) with a configurable CLI host (`--socket`, `--token` / `LITMUS_AUTH_TOKEN`, `--workers`, `--chunk-radius`, `--entity-radius`, `--reconnect-ms`). `Gateway` splits blocking UDS I/O across a persistent action-writer thread (checking `session_id` to drop stale cross-session frames, with a socket write timeout) and a per-connection reader thread (dispatching `ServerPush` directly into `SharedWorld`/`Router` and correlating concurrent RPC replies via `pending_rpcs`), with zero nested locks and clean `Drop`/`shutdown` joins. `LitmusClient` and `vision_preview` remain untouched; no new Cargo dependencies were added.

**Offline evidence:** `cargo test --locked --all-targets` passed **131 tests** (128 previous + 3 mock-`UnixListener` + real-SHM gateway tests covering stalled inbound reads with prompt outgoing stops and 2-bot isolation, disconnect/reconnect with reused `BotId` dropping stale frames and waiting for fresh state, and `ServerError`/EOF failing pending RPCs promptly). Release `engine::` tests (11/11), doc tests, all-target Clippy (`-D warnings`), release `litmus-engine` binary build + `--help`, and `vision_preview --demo --once --ascii` passed. Live `litmus-server` run remains pending.

## 3.4 execution note

[Measurements, commands, failure paths and limitations](stage_3_4.md) cover the concurrent worker sweep, planner complexity, fault injection, diagnostics and disposable two-bot Fabric run. Keep four workers as a configurable default, bounded event folding and dedicated blocking reader/writer threads. `--diagnostics` logs worker snapshots; no new dependencies.

## 3.5.1 execution note

**One authenticated session controls all bots.** In `litmus-mods` `f0f7faf`, `SessionManager` admits the first valid controller. An extra login (including a preview or debug client) gets `409` and closes. No observers, per-bot ownership, protocol changes or new dependencies. The controller's disconnect discards queued commands and schedules zero movement plus Carpet `STOP_ALL` for every registered bot at the next server tick, before replacement commands. Bots stay spawned. A reconnect racing the old socket's close may briefly see `409`.

**Live verification:** use the [disposable platform and environment](stage_3_4.md#repeatable-two-bot-smoke-test) with the updated mod. Run `cargo test --locked --release --test live_engine exclusive_controller_disconnect -- --ignored --nocapture`. The [test](../tests/live_engine.rs) drives two bots, checks that rejecting a second login leaves both moving, disconnects without a stop, waits 800 ms and checks positions before sending any new control. On Minecraft 1.19.4 both bots coasted about 0.47 blocks and stayed still across nine more list replies, then moved backward on the replacement connection. Both opt-in tests passed together twice and the active case passed three additional standalone runs. An earlier run failed the existing flat-route position check before reaching disconnect; the cause was not reproduced. The cases now run independently, with unchanged position tolerances.

**Self-review and checks:** verified that rejected, duplicate and old closes cannot stop the replacement and that cleanup is independent of observation subscriptions and the command backlog. 14 Java core tests, Fabric build, 135 Rust offline tests (three opt-in cases skipped), doc tests, strict all-target Clippy, release host and preview builds, CLI help and offline ASCII smoke passed. Live evidence covers movement; other held actions are covered by the stop frame and Carpet's `stopAll` implementation, not measured separately in-game.

## 3.5.2 execution note

[Swimming and bank exit](stage_3_5_2.md) passed the original deep crossing ten consecutive times. Rust waits for water contact to request lift; Fabric holds jump underwater and releases it on exit. No change to pathfinding or budgets. A fully sealed exit took the old 600-tick limit. Follow-up: the shared `MoveTo` default is now 400 simulated ticks (20 seconds at 20 TPS), including partial continuations; the 100-tick no-progress limit is unchanged.

## 3.5.3 Death, despawn and respawn

**Next: investigation and design review, not approved implementation.** In the [Stage 3.4 live probe](stage_3_4.md#additional-scenario-probes-and-release-blockers), lethal damage interrupted `Wait` at tick 42662, then Carpet removed the fake player. That proves death notification in that run, not same-ID respawn. Test lethal damage separately from explicit despawn or a console kill.

- **Trace the server path:** in `litmus-mods/litmus-server`, inspect Fabric's `EventBridge` death/respawn callbacks and `CarpetBotAdapter` (`hasBot`, `listBots`, `applyActionFrame` → `RESPAWN`, `despawnBot`). Disconnected players can be removed from the registry, and `applyActionFrame` returns early for them. Check when core `SessionManager.onServerTickEnd` removes the subscription and whether a final event has a state to accompany it.
- **Trace the engine path:** start with [event detection](../src/reflex/detection.rs), [actor lifecycle](../src/runtime/actor.rs), [worker routing](../src/engine/mod.rs) and the [existing respawn action](../src/control/mod.rs). Distinguish the logical `BotId`, Minecraft entity ID, actor generation, control epoch and connection. A bot death is not a session disconnect.
- **Ask before choosing:** should death retain a logical bot for explicit respawn, or retire it and require a new spawn? Explain the effects on IDs, subscriptions, private fog, inventory and stale commands. Do not assume automatic respawn or a new wire contract.
- **Proposed acceptance checks:** on the [disposable two-bot fixture](stage_3_4.md#repeatable-two-bot-smoke-test), interrupt an active operation exactly once, release held inputs, reject stale decisions and ensure the second bot keeps running. Verify the chosen recovery path waits for fresh observations and never resumes the old operation. Explicit despawn must not resurrect a bot. Record ticks, IDs, generations, epochs and terminal results.

## Later Stage 3 work

- **3.5.4 — Empty-section updates:** reproduce `TargetNotVisible` when adding a platform to a previously empty section at y=64. Compare a prepopulated section, SHM publication, client mapping and actual sight lines before attributing the failure to the server.
- **3.5.5 — Interactive verification:** finish the [preview checklist](../examples/vision_preview/README.md#verification) and rerun the live regressions on their respective fixtures. Record any unresolved failures before Stage 4.

## Outside Stage 3

The external Controller Gateway, scripted controller interface, and wire contract belong to Stage 4. Semantic interpretation is Stage 5. Broader integration, optimization, and the final three-layer design record are Stage 6. L1/L2 remain future Go services. Do not conflate the Minecraft server protocol with the future controller protocol.
