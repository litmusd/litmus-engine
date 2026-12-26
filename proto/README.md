# Contracts

`litmus/engine/v1/engine.proto` is the authoritative controller contract. Set language-specific import paths in the consuming generator, not in this schema.

`litmus/server/v1/server.proto` is an exact snapshot of `litmus-server` commit `5277182de2677d00dd2c17db61f5dad8092ea7dd`, under `proto/` at the same path. To upgrade, copy from a reviewed upstream revision, update this pin and verify framing, SHM and offline tests before a live smoke test. Never edit the snapshot independently.

Keep v1 changes additive. Reserve deleted field names and numbers. New mandatory behavior or incompatible encoding needs a new version; do not infer compatibility from product versions. Cargo compiles both files locally with `protoc`.
