# Stage 3.5.4 — empty-section updates

**Scope:** repair the transition from a reported all-air section to a populated SHM section. Keep in-place updates of mapped sections (including removal of their last block), existing budgets, slot generations and per-actor visibility checks. No schema, planner, camera or dependency changes.

## Reproduction before the fix

On an isolated Minecraft 1.19.4 / Carpet 1.4.101 server (`litmus-mods` `fb92400`, `litmus-engine` `8ad60c6`), start on stone at y=64, feet at y=65, z=-0.5, yaw 0, looking into the next chunk. Target feet `(x,65,4)`. Compare top-face hits at pitch 22° and 18°. For the first probe only, log `patchBlock`'s result in the disposable server copy. Verify the target is stone in the server console and capture deltas, SHM entries, voxel data, fog and admission from the client.

- x=8: a 3×7 platform built before subscription was mapped (slot 5, generation 2), visible and admitted.
- x=24: a lone stone at (31,64,14) ensured a mapping. The later platform delta at tick 882 patched slot 12 in place. State ID and mask changed from 0/0 to 1/1, the floor was visible and `MoveTo` was admitted.
- x=-8: section (-1,4,0) had already been announced empty. A 21-block platform produced the correct delta at tick 905, but `patchBlock` returned false and there was no new mapping. Rust still saw air (0/0, passable, no top hit) at both angles. `MoveTo` rejected `TargetNotVisible` at tick 912. One stone at (-24,64,4) reproduced the miss at tick 927.

The gap was before raycasting: empty descriptors consume no slot and the session's sent-key set suppressed further publication.

## Fix and limits

`litmus-mods` `034a763`: `SessionManager.onServerTickEnd` deduplicates patch misses by dimension and signed section coordinates. `ClientSession.evictSection` forgets just those keys for SHM clients, even with no current subscriptions. Normal streaming visits loaded sections within subscription radius, publishes the current contents once across overlapping profiles and sends the mapping before bot states. A failed publication consumes one extraction attempt and remains reserved only until the end of the streaming pass. The next tick can retry without another delta. `WorldDeltaCollector` skips the full voxel scan if there is no free slot for a new populated section. Empty descriptors still need no capacity. Existing mappings continue receiving patches, even after their last block disappears.

The existing budget and free slots still limit publication. Until a deferred mapping arrives the client may still see the previous empty section. There is no new eviction policy or latency guarantee under sustained exhaustion. This fix depends on Fabric delivering a delta; it does not rescan the entire world. The Rust production path is unchanged: `SharedWorld` validates the new mapping and actors learn only from their own scans, not from deltas.

## Repeatable live regression

Use a fresh, empty, isolated SHM-enabled Fabric server, loopback only, with a dedicated world, socket, private console FIFO and temporary token. Pass stdin through Gradle and keep a writer open. These commands and the test **replace terrain**. Use the Overworld, normal tick rate and default extraction budget. Before any bots subscribe:

```text
gamerule doMobSpawning false
gamerule doDaylightCycle false
time set noon
forceload add 32 -16 47 15
fill 32 64 0 47 79 15 air
fill 32 64 -6 47 64 -1 stone
```

Set `LITMUS_SECTION_TEST_SOCKET`, `LITMUS_SECTION_TEST_CONSOLE` and `LITMUS_AUTH_TOKEN` for that server. Run `cargo test --locked --release --test live_sections -- --ignored --nocapture`. To repeat, clear the platform **and restart the disposable server** or unload the chunk: clearing alone deliberately leaves the slot mapped. Check the player list after interruption.

The [live test](../tests/live_sections.rs) spawns two bots looking in opposite directions, waits for `FLAG_EMPTY`, confirms rejection, then builds a 3×7 platform. Both actors share one real SHM mirror. It requires a single mapping on the delta tick before state delivery, unchanged private knowledge for the bot looking away, and grounded arrival for the observer. The [offline test](../src/engine/world.rs) also injects an incorrect generation, checks that publication alone does not grant visibility, and turns the other actor to see the floor.

## Results and self-review (2026-12-20)

- Both controls still passed. At x=-8 the 21-block platform produced a single mapping at tick 1059 (slot 41, generation 2), the same tick as the delta. Rust read 1/1 and a visible, standable stone floor. The single-block case mapped at 1079. Both were admitted.
- Automated live run: section (2,4,0) was empty at 5034 and mapped at 5037 (slot 55, generation 2). The facing bot arrived at (40.50,65.00,4.43) at 5070. The other bot still rejected `TargetNotVisible` and its remembered target cell did not change.
- Separate probe: walk from (56.5,64,0.5) toward (56,64,6) on a y=63 floor. After movement started, `fill 48 64 4 63 66 4 stone` mapped the previously empty section at 6152. `BodyBlocked` caused a stop and replan at 6153; `NoReachablePath` at 6194. Removal at 6195 retained slot 66 generation 2. A single replacement at (56,64,4) was not observed from the bot's final viewpoint. The console confirmed stone and a reconnect found it mapped. From the original facing position the repeat showed solid → passable → solid at ticks 6955, 6960 and 6966 with unchanged mapping. In-place writes are not an atomic per-tick snapshot.
- Reviewed retries, overlap, subscription gaps, stale generations, and the distinction between mapping and visibility. Java tests use a real ring with a fake terrain provider for negative coordinates, Y=63/64/79/80, budget spillover, overlapping subscriptions, no subscribers, out-of-range updates, unload and one-slot exhaustion/recovery after the grace period. These pressure cases were not forced on Fabric.
- 18 Java core tests and Fabric build passed. 140 offline Rust tests, 16 release engine tests, doc tests (none), strict Clippy, touched-file rustfmt, release host/preview, CLI help and ASCII demo passed. Removed an unnecessary test clone flagged by Clippy and reran checks. LSP was inconclusive. All four live engine tests and all 13 swim tests passed on their own terrain fixtures. The development server was stopped with zero players.
