# Stage 3 — Engine runtime and infrastructure

**3.1 and 3.2 verified offline; later stages proposed only.** The [handoff](../HANDOFF.md) describes the working single-bot runtime and later stages. The [verification record](runtime_verification.md) distinguishes offline results from pending live checks.

The goal is a runnable Rust engine that manages multiple bots against Minecraft without changing the behavior of a single [BotActor](../src/runtime/actor.rs). For identical ordered inputs and world views, a worker must produce the same per-bot results as direct execution.

## Architecture to preserve

- **Ownership:** the supervisor owns the registry and lifecycle. A fixed pool of dedicated `std::thread` workers owns the actors, initially with static assignment and one mutable owner per bot. No thread per actor, shared mutable actor handles or blocking socket calls in a tick.
- **Identity:** route by session, bot and actor lifetime. A control epoch invalidates decisions within that lifetime; an execution ID identifies an accepted operation. Neither protects a replacement actor by itself. Check identity on inbound commands and observations and again before dispatching queued controls.
- **Time and ordering:** server ticks drive execution, not a polling timer. Preserve the server's event → world updates → bot state → entity snapshot order. Apply relevant events and world updates before advancing a state. Use the latest available non-future entity data with source timestamps. Count elapsed simulation time across gaps; do not replay missed actions.
- **Delivery:** use bounded channels. Coalesce only replaceable snapshots, preserving prerequisites such as inventory updates. Never silently discard critical events, stops, discrete actions or terminal results. Define overload handling before enabling live ingress. A stop must not wait for the next observation, and older queued movement must not restart a stopped bot.
- **Perception:** share terrain backing, palette and immutable camera tables. A worker borrows a validated local view for one observation. Keep fog, visible entities, inventory and camera buffers private. Operations never query the raw mirror.
- **Failure:** connection loss belongs to the gateway and supervisor, not `InterruptReason`. Invalidate the session, suspend work, clear obsolete inputs and resynchronize before admitting new work. Never promise a stop was delivered over a lost connection.

## Delivery milestones

Each row identifies the deliverable and the evidence needed to move on. The supervisor and workers can initially use synthetic inputs and an in-process test harness. Replace test wiring with bounded scheduling in 3.4, not a second actor loop.

### A. Concurrent runtime without Minecraft

| Stage | Deliverable | Acceptance example |
| --- | --- | --- |
| 3.1 Foundation | Configuration, ownership boundaries, session and actor-lifetime identities, typed local messages and errors. | Recreate the same bot ID; reject old traffic even if the new actor has the same epoch and execution sequence. |
| 3.2 Supervisor | Bot registry, assignment policy, creation/removal, suspend/reset/resume and shutdown transitions. | Duplicate registration cannot create two owners. Removal finalizes active work once and invalidates pending work. |
| 3.3 Worker pool | Fixed standard threads, static assignment, exclusive actor ownership and orderly worker joins. | Replay independent actors on one and multiple workers. Compare per-bot outputs with [serial replay](../tests/runtime_scenarios.rs), not global completion order. |
| 3.4 Mailboxes and scheduling | Bounded routing, ordered events, coalesced states, prompt stops, fairness and explicit overload handling. | Stall one consumer and flood replaceable states. Preserve damage and terminal delivery, bound memory and keep unrelated bots responsive. |

### B. Live engine

| Stage | Deliverable | Acceptance example |
| --- | --- | --- |
| 3.5 Shared world mirror | Integrate existing terrain, palette and entity mirrors with validated SHM generations and safe read lifetimes. | Recycle a section slot during updates. No stale data reaches perception; two viewpoints still yield independent knowledge. |
| 3.6 Server gateway | Authentication, UDS framing, request correlation, subscriptions and independent read/write progress. | With inbound reads stalled, send a stop to a writable peer. Handle partial frames, blocked writes and disconnects without wedging a worker. |
| 3.7 Engine integration | Replace the [placeholder binary](../src/main.rs) with a configurable host joining supervisor, workers, mirror and gateway. Keep the manual preview. | Drive two bots through a scripted local harness, first with a test peer, then on an authorized test server. Verify routing and control isolation. |

### C. Reliability and verification

| Stage | Deliverable | Acceptance example |
| --- | --- | --- |
| 3.8 Recovery and shutdown | Session invalidation, reconnect policy, fresh subscriptions and mappings, resynchronization barrier, controlled shutdown. | Disconnect during movement, reconnect with reused bot IDs, reject stale frames and wait for fresh state. Verify server-side sticky-input cleanup separately. |
| 3.9 Diagnostics | Per-worker timing, queue depth and age, coalescing counts, stop latency, missed budgets and lifecycle diagnostics. | Identify a deliberately overloaded worker and trace a delayed stop by bot/session without logging secrets. |
| 3.10 Verification | Concurrency regression tests, fault injection, sustained mixed workloads, scaling comparisons and live checks. | Compare with Stage 2 traces and release baseline; record p50/p95/p99, overruns, RSS and recovery behavior. Clearly mark missing live evidence. |

## 3.1 first slice

**Execution note:** implement only the synchronous routing boundary in `src/engine`, leaving `BotActor`, preview and IPC unchanged. The first milestone adds explicit positive limits and one checked identity issuer per engine. Keep the issuer across sessions; replacing a bot allocates a fresh lifetime, while resetting it preserves the key.

1. Validate nonzero worker count and queue capacities. Define local routing identities independently of sockets, channel implementations and wire schemas.
2. Wrap existing actor commands and outputs in owned routing metadata. Keep borrowed world views local to a worker; do not put SHM references into queued messages.
3. Use a synthetic observation → start `Wait` → advance → terminal result test. Verify the response carries the original bot/lifetime and execution identity. Reject a wrong bot, replaced lifetime or obsolete session without mutating the current actor.
4. Test an old outbound movement frame after cancellation and a replacement session. The route must reject it without losing the original terminal result. A later observation alone must not invalidate a current-epoch decision.

**Completed checkpoint (2026-12-16):** [ActorSlot](../src/engine/slot.rs) validates routes and payload IDs before calling the actor. Cancellation checks both scoped tokens. [PendingControl](../src/engine/output.rs) captures the post-transition epoch and consumes only the frame at validation, borrowing the current slot or rejecting absent authority. Keep the original route on results and reports even after retirement. The harness supplies the current owner; registry uniqueness, same-epoch ordering and synchronization with a real writer remain unproven. No threads, queues, gateway, reconnect logic or controller protocol were added.

**Offline evidence:** `cargo test --locked --all-targets` passed 132 tests (120 baseline + 12 foundation). Release `--lib engine::` and `--test runtime_scenarios` passed, as did doc tests, all-target Clippy with warnings denied, release preview build and `--demo --once --ascii`. [Routing tests](../src/engine/tests.rs) compare direct and routed transitions and force actor-local ID collisions. [Dispatch tests](../src/engine/tests/dispatch.rs) retain real movement through cancellation, replacement and damage. Routed observations were synthetic; no live or concurrent capacity claim.

## 3.2 execution note

**Completed offline (2026-12-16).** The [supervisor](../src/engine/supervisor/mod.rs) reserves the least-loaded worker (lowest ID breaks ties), including during creation and retirement. Only [logical owners](../src/engine/supervisor/worker.rs) store slots. Creation refusal rolls back; uncertain ownership blocks reuse. A valid first state enables commands. Hard suspension resets perception, pending reflexes and clock, not lifetime or execution counter. Resume requires a fresh state. Capture `InputRoute` before buffering: reset rotates its generation independently of decision epochs. This cannot identify unstamped old network data.

[Retirement](../src/engine/supervisor/lifecycle.rs) returns the final result separately from stop disposition and retirement acknowledgement. Retry only outstanding retirement, not finalization. [Invalidation](../src/engine/supervisor/session.rs) disables admission and dispatch before local teardown; activate a fresh session only after all owners retire. Drain completion means no reservations remain, not that any stop reached Minecraft. Stop handoff is an offline sink. Synchronous owner calls and typed replies are not a threaded protocol: move calls requiring slot borrows onto the owning threads in 3.3. No real queues or reconnect logic.

**Evidence:** 141 all-target tests (132 baseline + 9 supervisor), 21 release engine tests and both release replays passed. Doc tests, Clippy with warnings denied, touched Rust formatting, release preview build and offline ASCII smoke passed. [Tests](../src/engine/supervisor/tests.rs) include direct-slot parity, delayed creation, stale inputs and retirement refusal. [Drain tests](../src/engine/supervisor/tests/drain.rs) cover mixed shutdown and 10,000 actions (seed 501, 32 bot IDs, four logical workers), checking reservation counts, ownership and terminal accounting. Synthetic observations only; no live or concurrent evidence.

## Decisions still open

- **Gateway I/O at 3.6:** default to dedicated blocking reader/writer threads for a small number of persistent connections. The [current client](../src/ipc/client.rs) is blocking; splitting reads, writes and request correlation needs explicit design. Consider Tokio for gateway I/O and timers only if connection management warrants a new dependency. Keep CPU workers separate either way: DDA and A* have no natural async yield points. No Tokio comparison has been measured and no new dependency is approved.
- **Queue policy at 3.4:** decide capacities, stop priority, fairness and the response to a stalled state stream. The [detector](../src/reflex/detection.rs) retains signals until an applicable state arrives. A bounded mailbox alone does not bound signals already forwarded to it. Test this failure mode rather than dropping events.
- **Sizing at 3.10:** 64 sequential warmed idle actors took 36.79 ms median and 128 took 74.13 ms against a nominal 50 ms budget. These are not worker-count recommendations. Measure skew, active planner memory, difficult searches, varied scenes, gateway costs and tail latency before changing assignment or camera fidelity.

## Outside Stage 3

The external Controller Gateway, scripted controller interface and wire contract belong to Stage 4. Semantic interpretation is Stage 5. Broader integration, optimization and the final three-layer design record are Stage 6. L1/L2 remain future Go services. Do not conflate the Minecraft server protocol with the future controller protocol.
