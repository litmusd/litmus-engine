# Litmus bot behavior — engineering handoff

**Next design review: [Stage 3.3 — Server gateway, reconnect & engine binary](docs/stage_3_plan.md).** As of 2026-12-17, Stages 1, 2, 3.1 (threaded `WorkerPool` + thin `BotManager`), and 3.2 (`SharedWorld` over `ShmArena` in `src/engine/world.rs`) are implemented and verified offline. The [live checklist](examples/vision_preview/README.md#verification) is still pending. The runnable integration is `vision_preview`; the engine binary remains a placeholder. No production gateway or Go backend exists yet.

| Status | Where to start |
| --- | --- |
| Shipped in the checkout | Stage 1 perception, navigation and reflexes; Stage 2 single-bot runtime, manual preview and offline verification; Stage 3.1–3.2 threaded `BotManager`, `WorkerPool`, and `SharedWorld` (`src/engine/`). See [implementation map](#what-is-implemented). |
| Evidence | [120 baseline tests, repeat measurements and 200,000-tick soak](docs/runtime_verification.md); [Stage 3.1–3.2 offline tests (128 total)](docs/stage_3_plan.md#32-execution-note). |
| Next decision | Review [Stage 3.2 evidence](docs/stage_3_plan.md#32-execution-note) and propose Stage 3.3 (split UDS reader/writer gateway, reconnect handling, and `src/main.rs`). |

### Runtime execution note

- Call `ingest_events` before the corresponding or next coalesced state. `tick_world(state, &world, advancement)` and trusted synthetic `tick` share validation, observation updates, reflexes and execution. Dimension changes clear fog; same-dimension respawn retains it. Frozen observations refresh perception without spending simulation time.
- Supply a `WorldView` for the bot's current dimension and position. Share the immutable retina and palette; actors retain only their own camera buffers and knowledge. `observation()` exposes state and visible entities with source ticks. `perception_debug()` borrows hits, fog and visibility. Missing inventory is unknown; only a matching nonzero hash carries a snapshot forward.
- Capture `control_epoch()` when requesting a decision. `start_operation(epoch, request)` returns a bot-scoped execution ID. Normal ticks, completion and failure preserve the epoch. Cancellation, `abort_control_epoch(epoch)`, reset and new reflex incidents invalidate old decisions. Epoch abort never overrides active recovery. Privileged reset clears perception, pending signals, reflexes and clock, not the execution counter. Tokens are scoped to the actor lifetime; session replacement is a Stage 3 concern.
- `RuntimeOutput` separates terminal `result` from `reflex_started` and `reflex_report`. A recovery may be preempted by a new incident in one frame. Interrupted operations never resume. Check `navigation_blocked()` even if `active_reflex()` is empty after timeout.
- The live preview forwards ordered events and world observations to one actor. `arm_preview` defers fixed or dynamic admission until the next advancing observation after reflex arbitration. An armed request has no execution ID. The adapter owns manual controls, selection, debug planning, HUD and IPC. Offline `--demo` is a separate free camera.
- `OperationRequest` also supports stationary operations: LookAt (point or absolute angles), Scan (Horizon/Ground/Surroundings), Wait (1–1,200 simulated ticks). `operation_progress()` exposes progress. Successful scans return `RuntimeOutput.scan_summary` with up to 64 distinct sightings, not permanent visibility. Preview: O looks at T selection; F1–F3 scan; F4 waits 40 ticks.

## Start here in a new harness

1. Open the **same workspace checkout** if possible: `/home/potato/Projects/litmus`. Read `../AGENTS.md` from this repository and any applicable repository instructions. Work in `litmus-engine` for L3. This handoff is a snapshot, not a request to implement every remaining stage at once.
2. Check the checkout rather than assuming a particular branch or remote state. Reference points: `dc259fc` (Stage 1 integration), `91686d8` (shallow-water fix), `6c1639b` (Stage 2.6), `cfdda6e` (offline baseline), `494416c` (extended benchmark).
3. From `litmus-engine`, run `git status --short --branch`, `git log -6 --oneline`, and `git merge-base --is-ancestor 494416c HEAD` (expect exit 0 on this history). If history differs, verify the runtime and benchmark sources before proceeding. Inspect staged and unstaged changes in each repo you touch. Don't reset or overwrite existing work.
4. Check for live feedback. Read the [Stage 3 plan](docs/stage_3_plan.md), [src/engine/mod.rs](src/engine/mod.rs), [src/engine/world.rs](src/engine/world.rs), and [src/ipc/client.rs](src/ipc/client.rs) before proposing Stage 3.3 (split blocking UDS reader/writer gateway, reconnect resync, and `src/main.rs`).

**Copyable opening prompt:**

> Read the workspace AGENTS.md, litmus-engine/HANDOFF.md, docs/runtime_verification.md and docs/stage_3_plan.md in the engine repo. Check for live feedback and propose a minimal Stage 3.3 design (split blocking UDS reader/writer gateway wired to BotManager + SharedWorld, disconnect/reconnect resync, and replacing placeholder src/main.rs), with acceptance cases. Wait for approval before implementing it. Keep transport out of the actor and preserve the manual previewer.

## What we're building and why

The goal is autonomous Minecraft bots that act on **their own observations**, not omniscient access to the server. There are three behavior layers, not three processes per bot:

| Layer | Owner | Decision boundary |
| --- | --- | --- |
| L1 strategic planner | Future Go backend, strongest LLM; latency not guaranteed | Own goals, long-term memory, provisional plans, permissions and task budgets. Revise a task or plan when the assumptions change. |
| L2 tactical controller | Future Go backend, fast tool-calling LLM | Own one task, a compact observation and recent attempts. Choose a method or another waypoint, watch for significant changes, report success or abort with evidence. Don't poll an LLM every tick. |
| L3 execution engine | `litmus-engine`, deterministic Rust, server-driven at nominal 20 Hz | Execute concrete operations. Perceive, plan locally, validate movement, recover within budget and handle immediate in-game danger without an LLM. May change the route, not the goal. |

**Reference scenario:** L1 wants to reach a village across a river. Its tasks are approach the near bank, cross, then reach the village. If the river isn't visible, L2 explores toward the remembered direction using visible waypoints. L3 rejects unseen walking destinations, executes an admitted route, and reroutes around local obstructions. If the waypoint is impossible, L2 chooses another; if the river isn't where expected, L2 escalates to L1. A newly discovered landmark can wake L2 without stopping a safe action. An emergency can preempt it immediately. Landmarks, watches and LLMs are planned, not implemented.

### Repositories and workflow

- `litmus-engine/` (this repo): Rust perception, navigation, operations, reflexes, IPC client and previewer. `src/main.rs` still prints `Hello, world!`. Do not assume a production runtime exists.
- `../litmus-mods/`: Java Minecraft server integration (`litmus-server`, Fabric/Carpet, Gradle). Read its `AGENTS.md` before changes. Preserve unrelated files.
- `../litmus-proto/`: canonical shared Protobuf schema, currently `litmus/server/v1/server.proto`. No Go↔engine behavior transport yet. Do not edit generated bindings. The Java server protocol and a future controller protocol are different boundaries.
- Workspace references: `../architecture_plan.md`, `../architecture_plan_plain.md`, `../rust_vision_nav_design.md`. Older proposals mention `litmus-rust`, Tokio or features not yet built. Use the current checkout and the decisions below over older aspirational descriptions.
- Workspace rules include: announce scope and verification before work; obtain approval for substantial new designs; no subagents or worktrees. Keep local commits focused (≤7 files each), with tests and docs, inspect both diffs before committing, and do a separate self-review. No push, history rewrite or new production dependency without authorization. Check the actual instructions for the full rules.

## Reproduce the baseline

From `litmus-engine/`, use Rust with edition 2024 support, Cargo, `protoc`, and a Unix environment for UDS. `build.rs` defaults to the **sibling** `../litmus-proto`, not `./proto`. The latter was an uninitialized submodule here. If needed, set `LITMUS_PROTO_DIR` to a schema root containing `litmus/server/v1/server.proto` (e.g. an initialized `proto/`). No real tokens in code, commands saved to history, or commits.

```sh
cargo test --locked --all-targets
cargo test --locked --doc
cargo clippy --locked --all-targets -- -D warnings
cargo build --locked --release --example vision_preview
target/release/examples/vision_preview --demo --once --ascii
```

Stage 2.7 baseline: **120 tests passed**, including 28 runtime unit tests and 21 previewer tests. `--all-targets` matters because some tests live inside the example. Doc tests, Clippy, release preview build and offline smoke checks passed. The workspace has pre-existing formatting differences; format touched code without sweeping unrelated files. See [benchmark commands and timing boundaries](docs/runtime_verification.md#repeat-measurements-and-single-actor-soak) before comparing results.

### Outstanding live checks

See [the previewer guide](examples/vision_preview/README.md) for details. In an interactive terminal, set `LITMUS_AUTH_TOKEN` securely and substitute a running SHM-enabled server's socket and bot name:

```sh
cargo run --release --example vision_preview -- --socket /path/to/litmus.sock --bot Steve
```

- Look down at nearby ground and then ahead to populate private fog. **T** on any block face selects the feet position one block above it. This does **not** fabricate visibility: planning/start still require a visible top surface, standable support, and known body/head clearance. You can change view without reselecting.
- **Y → Enter** previews and follows a fixed route, stopping on invalidation. **B** after T starts dynamic `MoveTo` without needing Y. **Tab** shows personal fog. **H** toggles water while idle, invalidating old previews. **Backspace** cancels; manual controls override ordinary navigation. **P** and **]** pause/step the entire server; resume before quitting with **Q**. Offline `--demo` is a free camera, not a live movement test.
- Verify flat ground, stairs, drops, a newly seen obstruction with/without a known detour, and a river with visible dry banks. Compare water on/off. Verify interruption during movement/replanning, recovery timeout, death/respawn and dimension change. Record the HUD, server tick, position, route, fog and reason for failures. Synthetic tests feed state back to the engine; they do not prove real collision or swimming behavior.

## What is implemented

| Stage | Code to read | Behavior and limits |
| --- | --- | --- |
| Existing foundations | `src/ipc/`, `src/control/`, `src/vision/`, `src/nav/`, `src/action/` | Blocking UDS client, Protobuf frames, SHM mappings, DDA retina, entity visibility, fog, weighted A*, frontiers, control builder and atomic actions. An action is a maneuver; an operation composes actions. |
| 1.1–1.2 | `src/vision/visibility.rs`, `src/operation/mod.rs` | Current hits keyed to bot, dimension and server tick are separate from remembered terrain. `OperationContext` has personal state/fog and current visibility, not the world mirror. Rejection precedes execution. Terminal results are idempotent. |
| 1.3–1.4 | `src/operation/path_follower.rs`, `src/nav/rules.rs`, `src/nav/astar.rs` | Executes supplied walk, step-up, drop, climb and optionally swim steps. Checks active + next two steps against personal fog. In-flight jumps/drops prioritize a valid landing. `PathInvalidated` includes index, step and reason. Fixed-path completion does not prove goal arrival. No door, parkour or terrain-edit execution in this follower even though lower primitives exist. |
| 1.5 | `src/operation/move_to.rs` | `MoveTo::start` admits a visible walking goal. Losing sight afterward is allowed. `tick`/`tick_at` runs local A*, follows, replans or continues partial segments; verifies arrival. Defaults: 4,000 expansions/search, three recovery replans, 100 ticks without step progress, 600 overall. Stuck recovery can avoid the failed first step without editing fog. Productive partial continuation does not spend retries. |
| 1.6 | `src/reflex/`, `src/action/locomotion.rs` | Per-bot emergency arbitration. Process event batches and health/hurt-state changes; prioritize death/lifecycle reset, lava, low air, then damage. Damage stops the operation. At ≤80 air in water, rise until out or ≥120 air. Lava escape seeks a known adjacent bank or rises. Recovery capped at 60 simulated ticks; after timeout manual control remains available, navigation blocked until clear. Structured reports include operation kind, reason, position, ticks and outcome. Interrupted routes never auto-resume. |
| 2.0–2.2 | `src/operation/`, `src/runtime/{actor,clock,execution}.rs` | Renamed the former `skill` API to `operation` without compatibility aliases. Synchronous single-owner actor, identified execution, simulated time, cancellation, epoch abort and reset. |
| 2.3–2.4 | `src/runtime/{actor,perception,observation}.rs` | Ordered event ingestion and reflex-first arbitration; private camera buffers, fog, visibility, inventory and timestamped entity observations. |
| 2.5–2.6 | `examples/vision_preview/`, `src/operation/stationary.rs` | Actor-backed fixed-path debugging and dynamic movement, manual takeover, LookAt, Scan and Wait. |
| 2.7 | `tests/runtime_scenarios.rs`, `examples/runtime_bench.rs` | Deterministic replay, isolated versus interleaved execution, sequential population benchmark and single-actor soak. |
| Integration today | `examples/vision_preview.rs`, `examples/vision_preview/navigation.rs`, `examples/vision_preview/overlay.rs`, `examples/vision_preview/tests.rs` | **Read `live_loop`, `Navigation::observe_world` and `BotActor::advance` first.** The example translates hotkeys and pause/step acknowledgements, renders actor observations and sends controls only in interactive mode. |

Important defaults: `PathFollower::walking_profile` and `MoveToRequest::walking` forbid unknown traversal and default to **water off**. The **previewer** opts into water by default. `MoveProfile::direct` has more permissive planner defaults; don't substitute it for the operation profile. Only observed changes can invalidate terrain. Sparse rays can leave `?` gaps even on flat ground; consider deliberate camera inspection later, never hidden-world queries.

## Remaining L3 plan, in order

### Stage 3 — Engine Runtime and infrastructure

- Follow the revised [Stage 3 plan](docs/stage_3_plan.md): 3.1 worker pool & thin bot manager, 3.2 shared world mirror, 3.3 server gateway & engine binary, 3.4 verification & diagnostics. Use a fixed pool of dedicated `std::thread` workers (each exclusively owning its assigned `BotActor`s with a `Mutex + Condvar` coalescing inbox) and a thin `BotManager` for bot CRUD, static least-loaded pool assignment, routing, and clean shutdown. Validate invariants once at the real boundary; do not layer redundant checks or distributed-node state machines inside a single process. No Tokio dependency is approved.
- **BotManager:** thin bot registry (`BotId -> worker_idx`), add/remove/reset CRUD, least-loaded static assignment, session rotation/clear on disconnect, and worker shutdown joins. **Server Gateway:** split blocking UDS reader/writer threads on a cloned socket so reads cannot starve outgoing stops; auth, request correlation, subscriptions, and reconnection. **World Mirror:** shared terrain mapping and palette/entity data, with validated SHM generations and read-only local `WorldView` borrows per tick. No per-ray actor messages. The **Controller Gateway** connects external commands to bots (Stage 4).
- **Explicit user decision: connection loss is infrastructure, not bot behavior.** `ServerDisconnected` was removed from `InterruptReason`. Gateway detects loss; supervisor invalidates the session and sends generic lifecycle commands. Reconnect/resync before new work. Verify server-side sticky-input cleanup separately: a disconnected engine cannot deliver a stop. Don't add network failure logic to reflexes.
- The Java `SessionManager.onServerTickEnd` currently sends bot events, block deltas, section data, bot states, then entity snapshots. Tick state may be coalesced under backpressure. Drive execution by server ticks, use latest available timestamped entity data, and preserve event/world ordering. A world mirror is shared backing data for perception, **not shared bot knowledge**. Test blocked I/O, skipped ticks, stale mappings, reconnects, worker isolation and shutdown.

### Stage 4 — Controller interface

Start with a local scripted controller and typed command/result boundary. Add observation summaries, progress, relevant-change watches and reliable interruption delivery. Prove a controller can start, redirect and cancel movement while the engine stays responsive without an LLM. Agree the external wire contract separately; a future `litmus/engine/v1` schema belongs in `litmus-proto`, distinct from Java↔Rust. No Go service or external controller protocol was implemented in Stage 1.

### Stage 5 — Semantic perception (deliberately deferred)

Use the existing `HitGrid` and a separate visual palette. Start with scanline run-length encoding + union-find using material and depth continuity, then geometric features and temporal tracking. Report evidence and uncertainty: tree candidates, shorelines, elongated water with observed banks, open water, hills and cliffs. Don't claim ocean vs lake from an incomplete view. Stable IDs and change filtering should avoid repeated LLM notifications. No ML dependency planned. Consult `../rust_vision_nav_design.md` for the original algorithm proposal.

### Stage 6 — Integration, performance and final design record

Run scripted end-to-end scenarios and live Minecraft checks. Measure multi-bot throughput, tail tick latency, allocations, queue pressure and failure recovery before optimizing. Write the requested overall three-layer design document after implementation (suggested workspace file: `bot_behavior_design.md`). Distinguish shipped behavior from planned Go work. **This handoff is not that final design document.**

### After L3 — Go backend

Build the strategic planner and task-scoped tactical controller in a separate Go backend. Keep plan/task state in deterministic code, use asynchronous model calls, validate late responses and enforce permissions/budgets. L1 supplies objectives and constraints; L2 uses concrete L3 operations and escalates when it cannot satisfy the task. Revisit the river scenario as the first end-to-end acceptance case.
