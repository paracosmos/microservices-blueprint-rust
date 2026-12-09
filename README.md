# microservices-blueprint-rust

A Rust starter kit for microservices, written for learners: gateway, auth,
user and board services with axum, tonic (gRPC), SeaORM and Redis Streams.
It follows best practices by default. Where it trades them for cost (the
fly.io free plan), the code and docs say so and mark it as a compromise.

**New here? Follow the [runbook](docs/runbook.md)** (Korean): every step from
installing tools to a fly.io deployment, with a command to check each one.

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
| `crates/messaging` | event envelope, Redis Streams publisher and consumer |
| `migrations/` | Flyway SQL per service and database |
| `deploy/` | Dockerfile, compose (dev, CI), Helm chart, fly.toml, Jenkins, Argo CD |
| `scripts/` | deploy, migration, key generation and image build scripts |

## Docs

| Document | What |
| --- | --- |
| [docs/runbook.md](docs/runbook.md) | step-by-step guide: local, minikube, fly.io, CI/CD |
| [docs/deploy-fly.md](docs/deploy-fly.md) | fly.io layout and compromises |
| [docs/deploy-k8s.md](docs/deploy-k8s.md) | Helm chart and local Kubernetes |
| [docs/observability.md](docs/observability.md) | logs, traces, error tracking adapters |
| [docs/standards-review.md](docs/standards-review.md) | gaps against standards and best practices, applied or open |
| [docs/k8s-architecture-2027.md](docs/k8s-architecture-2027.md) | Kubernetes review: Gateway API option (on hold) |

## Run

Requirements: Rust via rustup (the toolchain is pinned in `rust-toolchain.toml`).
`protoc` is not needed; `protoc-bin-vendored` provides it.

```sh
cargo build --workspace
cargo test --workspace
docker compose -f deploy/compose/dev.yml up -d --wait   # PostgreSQL + Redis
```

Running all four services and calling the API is covered in
[runbook section 3](docs/runbook.md#3-로컬-실행-내-컴퓨터).

## Configuration

Each service layers `config/default.yaml`, then `config/<APP_PROFILE>.yaml`,
then environment variables `APP__<SECTION>__<KEY>`. `APP_PROFILE` is one of
`local`, `k8s`, `fly` and has no default; `.cargo/config.toml` sets `local`
for `cargo run`. Secrets such as `APP__DATABASE__URL` come only from the
environment. See `.env.sample`.

## License

Released into the public domain under [The Unlicense](LICENSE).
