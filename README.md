# microservices-blueprint-rust

A Rust starter kit for microservices, written for learners: gateway, auth,
user and board services with axum, tonic (gRPC), SeaORM and Redis Streams.
It follows best practices by default. Where it trades them for cost (the
fly.io free plan), the code and docs say so and mark it as a compromise.

Status: step 1, workspace skeleton. Services start and answer health checks;
features arrive step by step.

## Layout

| Path | What |
| --- | --- |
| `crates/core` | profile config, secrets wrapper, logging, HTTP helpers, shutdown |
| `crates/core-db` | SeaORM connection (PostgreSQL, MySQL, SQLite) |
| `crates/proto` | `.proto` contracts and generated gRPC code |
| `services/gateway` | edge gateway (lib + bin), does not depend on auth |
| `services/auth` | login and tokens (lib + bin), no database |
| `services/user`, `services/board` | `domain`, `application`, `adapters`, `app` crates |
| `services/edge-fly` | fly.io only: gateway + auth in one process (compromise) |

## Run

Requirements: Rust via rustup (the toolchain is pinned in `rust-toolchain.toml`).
`protoc` is not needed; `protoc-bin-vendored` provides it.

```sh
cargo build --workspace
cargo test --workspace
cargo run -p gateway          # http://localhost:8080/health/live
```

## Configuration

Each service layers `config/default.yaml`, then `config/<APP_PROFILE>.yaml`,
then environment variables `APP__<SECTION>__<KEY>`. `APP_PROFILE` is one of
`local`, `k8s`, `fly` and has no default; `.cargo/config.toml` sets `local`
for `cargo run`. Secrets such as `APP__DATABASE__URL` come only from the
environment. See `.env.sample`.

## License

Released into the public domain under [The Unlicense](LICENSE).
