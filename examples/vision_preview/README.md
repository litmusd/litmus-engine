# Manual navigation check

This live debug mode exercises current visibility, skill admission and fixed-path following (1.1–1.3). It does not run an LLM or automatically replan. The offline `--demo` remains a free camera.

From `litmus-engine`, set `LITMUS_AUTH_TOKEN` in the environment and use a running SHM-enabled server. Replace the socket path and bot name. Use an interactive terminal (120 columns × 35 rows for the full view).

```sh
cargo run --release --example vision_preview -- --socket /path/to/litmus.sock --bot Steve
```

1. Stand on flat ground. Aim down at the first couple of blocks, then look ahead with the arrows. This teaches the bot the nearby floor as well as the goal. The crosshair is `+`.
2. Press **T** on the top face of a floor block 4–6 blocks away. The HUD gives the hit and the intended feet position, one block higher. A side face, missing headroom or a hidden floor cannot authorize movement.
3. Press **Y** to preview a single strict A* search. **Tab** toggles a north-up 17×17 personal-fog inset at feet height. `B` bot, `T` target, `.` standable, `?` unknown, `#` obstacle, `~` water, `!` hazard. Route: `*` walk, `^` ascend, `v` drop, `H` climb. If the HUD says `Unreachable`, inspect `?` gaps, look around, face the goal again and retry **Y**.
4. Release manual inputs and turn off toggles. **Enter** arms the displayed path. The next advancing observation rechecks the goal. Changing the starting block invalidates a preview. A `PARTIAL` path ends at its frontier, not necessarily at the goal. Watch progress, current/next steps and the last navigation controls. After execution starts, the goal need not stay in view.
5. **Backspace** stops the follower; movement or look controls take over manually. If terrain changes, stop and plan again. **P** pauses/resumes the server and **]** requests a single step (Carpet; affects everyone on that server). Resume before quitting with **Q**.

## Verification

`cargo test --locked --example vision_preview` covers selection, real demo raycasting through fog and A*, stale previews, partial completion, manual takeover, frozen ticks, projection and the map. Live Carpet movement and timing still require the manual check above.
