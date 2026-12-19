# Manual navigation check

The live preview runs fixed paths and dynamic `MoveTo` through the Stage 2 Bot Actor. Both use only personal fog. No LLM is required. The offline `--demo` remains a free camera. Non-interactive live captures do not send movement or reflex controls.

Stop `litmus-engine` and other IPC clients first. A live preview takes the server's only controller slot, even when previewing just one bot. A second login gets `409`; disconnecting the controller clears held inputs for all bots. Offline `--demo` needs no connection. With `--despawn-on-exit`, the preview waits for a matching successful server reply on exit and reports a cleanup failure instead of silently leaving the bot online.

From `litmus-engine`, set `LITMUS_AUTH_TOKEN` in the environment and use a running SHM-enabled server. Replace the socket path and bot name. Use an interactive terminal (120 columns × 36 rows for the full view).

```sh
cargo run --release --example vision_preview -- --socket /path/to/litmus.sock --bot Steve
```

1. Stand on flat ground. Aim down at the first couple of blocks, then look ahead with the arrows. This teaches the bot the nearby floor as well as the goal. The crosshair is `+`.
2. Aim at **any face** of a block 4–6 blocks away and press **T**. The target is always the feet position one block above it. If the top is hidden, keep the selection and change your view before planning or running. Movement still requires a visible top and known clearance.
3. Press **Y** to preview a single strict A* search. **Tab** toggles a north-up 17×17 personal-fog inset at feet height. `B` bot, `T` target, `.` standable, `?` unknown, `#` obstacle, `~` water, `!` hazard. Route: `*` walk, `^` ascend, `v` drop, `H` climb. If the HUD says `Unreachable`, inspect `?` gaps, look around, face the goal again and retry **Y**.
4. Release manual inputs and turn off toggles. **Enter** arms the displayed path. The next advancing observation rechecks the goal. Changing the starting block invalidates a preview. A `PARTIAL` path ends at its frontier, not necessarily at the goal. Watch progress, current/next steps and the last navigation controls. After execution starts, the goal need not stay in view.
5. **B** after **T** runs dynamic `MoveTo` instead. **Y** is optional: B calculates a fresh route on the next advancing observation. The HUD and map follow each replacement route. Try revealing an obstruction with a known detour. **Enter** stops and reports the invalid step; **B** stops, then replans on the next tick. Unseen changes cannot be detected until observed.
6. **Backspace** stops either mode; movement or look controls take over manually. **P** pauses/resumes the server and **]** requests a single step (Carpet; affects everyone on that server). Resume before quitting with **Q**. Use the Stage 3.5.5 server or newer: earlier builds could keep moving fake players during a Carpet freeze.

**H** toggles water traversal when idle and discards the old preview. It defaults to **on** only in this tool. Select a visible, standable destination on the other bank. Look around to observe the crossing, then compare **Y** with water on and off. Water steps use `~`; enabling water does not permit swimming through unknown terrain. Test the route with **Enter** or **B**.

## Checking the Bot Actor

Watch `Epoch` and `Run #` on the controls row. `Armed` means the actor has not yet accepted an execution. Pause, arm **B**, then step once: a valid target should produce a run ID. **Backspace** should cancel immediately even while frozen. The epoch advances, the HUD shows the cancelled ID, and the next run gets a new ID. A manual camera turn should also stop the old movement without waiting for a tick. After an interruption, the last execution should remain interrupted even if the reflex later recovers. Resume the server before exiting.

## Camera and wait operations

Release manual controls and turn off movement/held toggles first. These operations start from the latest observation, discard any fixed-path preview and keep the selected target. Backspace or manual takeover cancels them. A reflex can interrupt them even while frozen.

- **T**, turn away, then **O**: aim at the selected feet position. Completion confirms orientation, not line of sight. **B** still requires a visible, standable goal.
- **Tab**, then **F2**: inspect nearby ground at 55° down and watch the fog map change. **F1** scans the horizon at 12° down. **F3** combines ground then horizon. Each sweep visits five directions, dwelling for two confirmed advancing observations each. The camera returns to its original orientation on success, not on cancellation or interruption. `entities=64+` means the scan saw more distinct entities than the summary retained. Current visibility always reflects the latest view only.
- **F4**: wait 40 simulated ticks. Pause with **P** and single-step with **]** to check the countdown. Frozen observations refresh vision without advancing the operation.

## Execution notes (1.4–1.5)

Fixed and dynamic runs check the current step and two upcoming steps, deferring later checks during a committed jump/drop. Dynamic defaults: 4,000 A* expansions per search, three recovery replans, 100 ticks without completing a step and 400 ticks overall (20 seconds at 20 TPS). Productive partial segments continue separately. The HUD reports recovery count, remaining ticks, continuation count and the last failure. Frozen observations do not advance the clock.

## In-game interruptions (1.6)

The controller checks the entire event batch and tick state before navigation. Death, dimension changes and respawn reset the route; lava takes priority over low air, then damage. Damage stops movement, including during a replan. Movement does not resume automatically. The HUD shows health, air, active reflex and recent outcomes. The preview retains eight reports.

Low air (≤80 in water) makes the bot rise until it leaves water or reaches 120 air. Lava escape steers toward a known adjacent dry bank or rises in place. These attempts own movement for up to 60 simulated ticks. If one times out, manual control is available but navigation remains blocked until the hazard clears. A successful lava exit means the bot left lava, not that fire damage has stopped. Transport and reconnect handling are not bot behavior.

## Verification

### Live checklist (record separately from offline tests)

See [Stage 3.5.5 scripted PTY evidence](../../docs/stage_3_5_5.md) for the live runs. This is a reusable checklist, not a claim of human review. On a disposable test world, record the server tick, epoch, execution ID, position, progress, reflex, expected result and actual result for each case. Keep the server running normally for the timing checks; only freeze a server you can safely pause.

- [ ] Complete flat, diagonal, stair and drop routes; compare fixed and dynamic runs.
- [ ] Cross shallow and deep water to dry land; compare water enabled and disabled.
- [ ] Reveal an obstruction with and without a known detour. Check the route never changes in response to unseen terrain.
- [ ] Confirm O reorientation, fog growth during F2/F3, restoration on success and no restoration on manual takeover.
- [ ] Pause F4, single-step, resume and confirm elapsed simulated duration. Cancel another wait while frozen.
- [ ] Take over using movement and a look-only key. Check for sticky movement and repeated terminal events.
- [ ] Observe damage during navigation and scanning, low-air recovery and timeout. Confirm no automatic resumption.
- [ ] Observe death, explicit **V** respawn and a dimension change. Use lethal damage, not Carpet `/kill`. Confirm old controls are released and cross-dimension fog is cleared.
- [ ] Run repeated operation changes for an extended session. Note stalls, control lag or unexpected restarts.

### Offline coverage

`cargo test --locked --example vision_preview` covers selection, real demo raycasting through fog and A*, stale previews, partial completion, manual takeover, frozen ticks, projection and the map. `cargo test --locked --test reflex` covers priority, deduplication, surfacing, lava escape and timeout. To check the live integration, compare dry and wet routes, then observe an in-game interruption during a run: the HUD should show a single outcome and no route should resume. The offline tests do not exercise live Carpet movement or the physical terminal. Use the checklist to assess readability and keyboard feel on a particular terminal.
