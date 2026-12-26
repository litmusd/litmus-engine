# Litmus Engine

Rust library and Unix service for bot perception, navigation and concurrent execution. Build with stable Rust (edition 2024), Cargo and a modern `protoc` (tested with 33.5). Both [protocols](proto/README.md) are included. No submodules or sibling repositories required.

## Run offline

```sh
cargo test --locked --all-targets
cargo test --locked --doc
cargo run --locked --example offline_path
cargo run --locked --release --example vision_preview -- --demo --once --ascii
```

`offline_path` plans around a hazard using synthetic terrain. The preview performs a synthetic perception pass. Ignored live tests require specific disposable worlds and are not part of these checks.

## Embed in Rust

Use `cargo add --path /path/to/litmus-engine` in your application. Import `litmus_engine` as in [offline_path](examples/offline_path.rs). Generate API docs with `cargo doc --no-deps`. Pin the revision when consuming from Git: library APIs are pre-1.0.

- For planning, populate `vision::FogOfWar` with known `NavCell`s, choose a `nav::MoveProfile` and handle `PlanResult` including incomplete or unreachable paths. A target is the feet cell, not its support block.
- For another source of observations supply terrain, entities, palette and retina through `runtime::WorldView`, or trusted per-bot inputs through `runtime::Observation`. These are library inputs, not socket endpoints. Never fill unknown cells with air just to make planning succeed.
- For IPC, `ipc::proto::v1` exposes server types and `engine_v1` exposes controller types. See the [wire guide](docs/protocol.md) and [minimal client](examples/engine_info.rs). A different backend can implement the same contract without linking this library.

## Run against Minecraft

The live process needs a local Server v1 peer with a readable SHM arena and no competing client. Set `LITMUS_SOCKET_PATH` to its Unix socket and `LITMUS_AUTH_TOKEN` to the corresponding token. It attaches to existing bots, so an empty world starts with zero actors.

```sh
cargo build --release --locked --bin litmus-engine
target/release/litmus-engine --socket "$LITMUS_SOCKET_PATH"
```

The Go gateway is optional. To expose Engine v1, supply a **different** `LITMUS_CONTROLLER_TOKEN`, set `LITMUS_ENGINE_SOCKET` to an unused path in a private directory, and run this **instead**:

```sh
target/release/litmus-engine --socket "$LITMUS_SOCKET_PATH" \
  --controller-socket "$LITMUS_ENGINE_SOCKET"
# In a second shell with the engine socket and controller token:
cargo run --locked --example engine_info
```

Wait for the attached count before sending requests. Only one controller is served at once. The gateway retries failed server connections by default; use `--reconnect-ms 0` to fail fast. A stale controller socket after a forced exit must be removed only after verifying the previous owner stopped. Run `--help` for tuning. Historical live scenarios are in [HANDOFF.md](HANDOFF.md).

A release tag `vX.Y.Z` must match `Cargo.toml`. The Linux x86-64 build ships the executable and the Engine v1 schema. Product versions do not select wire versions.
