# Stage 3.5.2 — swimming and dry-bank exit (2026-12-19)

Scope: ordinary surface crossings, held jump release, and low-air behavior. Requires `litmus-mods` `133eeb9` or later for the server-side fix. No diving, current compensation, new actions, dependencies, wire changes, or changes to A*, unknown-terrain policy or recovery budgets.

## Diagnosis and changes

- The [3.4 failure](stage_3_4.md#additional-scenario-probes-and-release-blockers) reproduced on Minecraft 1.19.4 / Carpet 1.4.101. With `litmus-mods` at `f0f7faf`, 50 repeated jump frames while submerged still let unsupported feet sink to y=56.27. The two-wide, three-deep crossing exhausted three replans (tick 1519).
- Carpet's one-shot jump only calls `jumpFromGround` on ground. `CarpetBridge` now selects continuous jump in water and one-shot elsewhere. The adapter-only trial reached breathable air (y=59.70) and completed the original crossing. Holding a single frame without further updates also caused another jump on land. `CarpetBotAdapter` therefore tracks swim holds and releases just jump on the first dry tick, before new commands. Movement with jump off, `STOP_ALL` and disconnect also clear it. Look-only updates do not release an underwater hold.
- Traces showed `Swim::tick` asking for jump before entering water. A land jump overshot the entry cell, sometimes producing `OffRoute` (including two diagonal replans). The [Rust action](../src/action/locomotion.rs) now waits for `in_water` before requesting lift. The [follower regression](../tests/operation_path_follower.rs) covers dry, airborne, wet and finished frames. No relaxation of floor checks or admission.
- The eight-wide case initially returned `NoReachablePath`: at 18° the bot saw the goal but not the support at z=10. A 12° look filled the gap through normal perception. The test includes this second viewpoint; automatic exploratory scanning is not part of this change.

## Reproduction

Use **only a disposable, empty, SHM-enabled test server** with Carpet and the updated mod. These console commands replace terrain. In a flat Overworld, clear weather, no other clients, at normal tick rate, run before connecting:

```text
gamerule doMobSpawning false
gamerule doDaylightCycle false
time set noon
forceload add -32 -16 63 31
fill -30 54 -3 55 60 20 stone
fill -30 61 -3 55 66 20 air
fill -26 60 2 -6 60 3 water
fill -5 58 2 5 60 3 water
fill 6 58 2 21 60 6 water
fill 22 55 2 41 60 9 water
fill 42 56 2 52 60 6 water
fill -28 55 10 -24 60 14 lava
fill -22 58 10 -14 60 14 water
fill -13 58 10 -5 60 14 water
fill -13 61 10 -5 61 14 stone
fill 2 61 12 6 61 18 stone
```

Stage 3.5.5 adds the isolated lava pool and one extra test for unsupported lift; the original 13 water/land tests below are unchanged. Use the updated Fabric mod with held lava jump for this test.

Set `LITMUS_SWIM_TEST_SOCKET` and `LITMUS_AUTH_TOKEN` securely for that instance. From `litmus-engine`:

```sh
cargo test --locked --release --test live_swim -- --ignored --nocapture --test-threads=1
```

[The fixture](../tests/live_swim.rs) spawns fresh profiles to avoid inherited air and velocity, feeds ordered pushes into `SharedWorld` and one real `BotActor`, and returns its frames to Minecraft. It logs tick, position, velocity, water/ground flags, air, current follower step, inputs, replans, last failure, terminal status and reflex reports. The step is sampled after advancing the actor; it can already show the next waypoint. Check the registry after interruption; cleanup is best effort. This fixture is separate from the Stage 3.5.1 flat platform.

## Live evidence

- Original pool: 10/10 consecutive `MoveTo` completions, zero replans, grounded at (0.50,61.00,5.28), still dry after ten further ticks. Shallow (2×1), medium (5×3), wide (8×6) and diagonal (5×3, two-block lateral offset) crossings passed. Water disabled: no reachable route, stayed on the bank.
- Vertical ascent recovered air without touching ground. Explicit jump release, exiting water without a follow-up frame, single land jump, cancellation during swimming and disconnect while rising passed. The disconnected bot had negative vertical velocity after reconnect without a replacement movement command.
- While waiting underwater, the low-air reflex interrupted at 80 air. In the open pool it recovered in 22 ticks by leaving water; under the roof it timed out after 60 ticks and navigation remained blocked. No automatic resumption.
- **Separate console-driven probes** (not part of the automated test count): start the medium route from x=13.5 after waiting 70 ticks for spawn protection to end. Once wet past z=3, apply `damage <bot> 2 minecraft:generic`: `Interrupted(DamageTaken)` at tick 15833, no resumption. On a fresh run, `fill 6 61 7 21 63 7 stone` blocked the bank. After two replans the bot passed around the wall at x=5 and reached (13.22,61.00,8.50), tick 16110. A wall spanning x=-25..53 instead exhausted the 600-tick operation deadline at tick 17672, with a stop and no false arrival. Clear the wall between trials using the same fill with `air`.

**Checks and self-review:** all 13 opt-in swim tests passed in one 86-second release run. `cargo test --locked --all-targets` passed 136 offline tests (16 opt-in tests ignored by default). Doc tests, strict all-target Clippy, release host/preview builds, ASCII demo, 14 Java core tests and Fabric build passed. The preview test had expected a jump on dry entry; it now requires forward without jump there and still checks jump on exit. Reviewed hold cleanup, real-observation boundaries and final positions. The live server ran in an isolated archive with matching adapter sources, then shut down. Rust LSP did not respond; Rust checks used Cargo.

**Limitation:** a sealed bank consumed the then-current 30-second budget at 20 TPS. The subsequent `MoveTo` default is 400 ticks (20 seconds), not a new blockage detector. In a repeat of the sealed-wall probe on Fabric, bot 10 started at tick 2537 and returned `Failed(Timeout)` at 2937 with zero forward input and jump off. The preview regression checks 399 ticks remain after one advancing tick separated by a long pause. Partial path continuation kept trying to rise at the wall after three replans. This is bounded, not prompt unreachable detection. It is not a guarantee of survival after movement stops; low-air recovery remains independently active.
