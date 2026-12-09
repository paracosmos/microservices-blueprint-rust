# microservices-blueprint-rust

A Rust starter kit for microservices, written for learners: user and board
services with axum, tonic (gRPC), SeaORM and Redis Streams, behind an Envoy
edge proxy (Gateway API + Envoy Gateway on Kubernetes, plain Envoy on fly.io
and locally).
It follows best practices by default. Where it trades them for cost (three
small fly.io machines, the machine cap of fly.io's Free plan), the code and
docs say so and mark it as a compromise.

**New here? Follow the [runbook](docs/runbook.md)** (Korean): every step from
installing tools to a fly.io deployment, with a command to check each one.

## Layout

| Path | What |
| --- | --- |
| `crates/core` | profile config, secrets wrapper, logging, HTTP helpers, shutdown |
| `crates/core-db` | SeaORM connection (PostgreSQL, MySQL, SQLite) |
| `crates/proto` | `.proto` contracts and generated gRPC code |
| `services/user` | members, notifications; gRPC server for board; hosts the auth module |
| `services/user/auth` | auth module (`user-auth`): sign-in, JWT, JWKS; talks to user only through ports, so it can become its own service ([how](services/user/auth/README.md)) |
| `services/board` | posts and comments, outbox relay; asks user over gRPC before writes |
| `deploy/envoy` | edge proxy config template (fly.io, local), rendered by `scripts/envoy/render.sh` |
| `crates/messaging` | event envelope, Redis Streams publisher and consumer |
| `migrations/` | Flyway SQL per service and database |
| `deploy/` | Dockerfile, compose (dev, CI), Helm chart with Gateway API, fly.toml, Jenkins, Argo CD |
| `scripts/` | deploy, migration, key generation and image build scripts |

## Docs

| Document | What |
| --- | --- |
| [docs/runbook.md](docs/runbook.md) | step-by-step guide: local, minikube, fly.io, CI/CD |
| [docs/deploy-fly.md](docs/deploy-fly.md) | fly.io layout and compromises |
| [docs/deploy-k8s.md](docs/deploy-k8s.md) | Helm chart and local Kubernetes |
| [docs/observability.md](docs/observability.md) | logs, traces, error tracking adapters |

## Run

Requirements: Rust via rustup (the toolchain is pinned in `rust-toolchain.toml`).
`protoc` is not needed; `protoc-bin-vendored` provides it.

```sh
cargo build --workspace
cargo test --workspace
docker compose -f deploy/compose/dev.yml up -d --wait   # PostgreSQL, Redis, Envoy (:8080)
```

Running both services behind Envoy and calling the API is covered in
[runbook section 3](docs/runbook.md#3-로컬-실행-내-컴퓨터).

## Configuration

Each service layers `config/default.yaml`, then `config/<APP_PROFILE>.yaml`,
then environment variables `APP__<SECTION>__<KEY>`. `APP_PROFILE` is one of
`local`, `k8s`, `fly` and has no default; `.cargo/config.toml` sets `local`
for `cargo run`. Secrets such as `APP__DATABASE__URL` come only from the
environment. See `.env.sample`.

Without `APP__DATABASE__URL`, the `local` profile falls back to a SQLite file
under `.data/` and logs a warning. `k8s` and `fly` refuse to start instead.

## Roadmap

This is a work in progress. Items below are not done yet.

Planned:

- Front ends: Next.js on Vercel, one app for members and one for admins, each
  assembling its own data as a BFF (in the Next.js server) and calling the
  public edge.
- Admin features inside user and board, authorized by a `role` claim at the
  edge and in the services.

Written but not yet verified end to end:

- Helm chart on a real minikube cluster (rendered and converted only).
- Jenkins and Argo CD pipelines.
- Google and Apple sign-in against real provider accounts (unit tests only).
- CORS preflight through the edge (`OPTIONS` to board returns 405).

## License

Released into the public domain under [The Unlicense](LICENSE).
