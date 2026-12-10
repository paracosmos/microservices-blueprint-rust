# AGENTS.md

Guidance for coding agents (Claude Code, Codex and others) working in this repository.

## What this is

`microservices-blueprint-rust`: a Rust microservices starter kit for learners. Two runnable services and shared crates behind an Envoy edge proxy, in one Cargo workspace (`Cargo.toml`). It is the Rust counterpart of the Kotlin repository `microservices-blueprint`; both keep the same layout, deploy targets and `.env.fly` keys.

| Crate / path | Package | Port | Role |
|---|---|---|---|
| `crates/core` | `blueprint-core` | — | Profile config, secrets wrapper, logging, HTTP helpers, Prometheus metrics, shutdown |
| `crates/core-db` | `blueprint-db` | — | SeaORM connection (PostgreSQL, MySQL, SQLite) |
| `crates/proto` | `blueprint-proto` | — | `.proto` contracts and generated gRPC code |
| `crates/messaging` | `blueprint-messaging` | — | Event envelope, Redis Streams publisher and consumer |
| `services/user` | `user-*` | 8082 (HTTP), 50051 (gRPC) | Members, notifications, mail, web push, account recovery; gRPC server for board; hosts `auth` |
| `services/user/auth` | `user-auth` | — | Library inside user: sign-in, refresh tokens (Redis), OAuth (Google, Apple), JWT issuance, JWKS |
| `services/board` | `board-*` | 8083 | Posts and comments, presigned file uploads (`/api/v1/files`, `APP__STORAGE__*`), outbox relay; asks user over gRPC before writes |

The edge is Envoy, not an application: `deploy/envoy` (local and fly.io) and Envoy Gateway through Gateway API resources on Kubernetes (`deploy/helm/blueprint`). There is no service discovery server: services reach each other by platform DNS (Kubernetes Service, fly Flycast, compose service name).

`auth` stays a separate crate so it can be split out again: it talks to user only through its ports (`services/user/auth/src/port.rs`). How to make it a service: `services/user/auth/README.md`.

## Commands

All commands run from the repository root.

```bash
cargo build --workspace
cargo test --workspace
cargo test -p user-auth                        # one crate

# Quality gate (the same as CI, .github/workflows/verify.yml)
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo deny check                                 # advisories, licenses, sources (deny.toml)

# Run a service (.cargo/config.toml sets APP_PROFILE=local for cargo run)
cargo run -p user-app --bin user
cargo run -p board-app --bin board
```

The toolchain is pinned in `rust-toolchain.toml` (keep `rust-version` in `Cargo.toml` in step). `protoc` is not needed: `protoc-bin-vendored` provides it.

**Run locally:** start PostgreSQL, Redis and Envoy with `docker compose -f deploy/compose/dev.yml up -d --wait`, then both services. Call the API through Envoy on `localhost:8080`; `scripts/e2e/smoke.sh` checks the edge end to end. See `docs/runbook.md`.

### Profiles, environment, images

- Configuration layers `config/default.yaml`, then `config/<APP_PROFILE>.yaml`, then environment variables `APP__<SECTION>__<KEY>`. `APP_PROFILE` is `local`, `k8s` or `fly` and has no default. Config files hold non-secret values only; secrets come from the environment.
- Without `APP__DATABASE__URL` the `local` profile falls back to SQLite under `.data/`; `k8s` and `fly` refuse to start.
- Key lists: `.env.sample` (local), `.env.k8s.sample`, `.env.fly.sample`. JWT keys: `scripts/gen-jwt-keys.sh`. `.env.fly` uses the same keys as the Kotlin repository; `FLY_API_TOKEN` in it picks the fly account (the two repositories deploy to different accounts).
- Image: one `deploy/docker/Dockerfile` for both services (`--build-arg PACKAGE=user-app --build-arg BIN=user`), built by `scripts/ci/build-images.sh` (`PUSH=0` builds only). `scripts/e2e/images.sh` runs two images in 256 MB containers behind Envoy and runs the smoke test; the `fly` GitHub Actions workflow builds, tests that way and deploys those images (`SKIP_BUILD=1 scripts/fly/deploy.sh`). fly machines are `shared-cpu-1x` 256 MB.
- Deploy: `deploy/helm/blueprint` + `scripts/k8s/deploy.sh` (`docs/deploy-k8s.md`), `deploy/argocd`, `deploy/jenkins`, `deploy/fly` + `scripts/fly/deploy.sh` (`docs/deploy-fly.md`).

## Architecture

### Hexagonal (ports and adapters) per service

Every service is split into crates by layer. When adding a feature, follow this structure rather than inventing a new one:

```
services/<svc>/
  domain/        pure domain types and rules, no I/O
  application/   use cases and the ports (traits) they need
  adapters/      implementations of the ports: db, http, grpc, events, clients
  app/           binary: config, wiring, startup and shutdown
  config/        default.yaml and one file per profile
```

Dependency direction: `app` -> `adapters` -> `application` -> `domain`. `domain` and `application` do not depend on axum, tonic or SeaORM.

### Authentication and request context

- `auth` (inside user) signs access tokens (RS256, issuer `blueprint-auth`, audience `blueprint`, key id `k1`) and publishes the public key at `GET /.well-known/jwks.json`.
- The edge (Envoy `jwt_authn`) verifies the `Authorization: Bearer` token against that JWKS, drops any client-sent `x-user-id` and `x-user-role`, then sets `x-user-id` from the `sub` claim and `x-user-role` from the `role` claim (admins only). Public paths (`/api/v1/auth/**`, `/api/v1/posts/**`, `/api/v1/terms/**`, `POST /api/v1/users` and the mail-code recovery `/api/v1/users/recovery/{request,confirm}`) accept a missing token but reject an invalid one; other `/api/**` paths require a token. Sign-in, sign-up and recovery are also rate limited per client address. Keep `deploy/envoy/envoy.yaml.tmpl` and `deploy/helm/blueprint` (`gateway.publicPaths`, `gateway.rateLimit`) in step.
- **Services trust `x-user-id` and `x-user-role`** and do not re-validate the JWT, so they must be reachable only through the edge (NetworkPolicy on Kubernetes, Flycast without public IPs on fly).

### Inter-service communication

1. **Synchronous**: gRPC from board to user (`crates/proto`, `members.user_grpc_url`), for example to check the member before a write.
2. **Asynchronous events**: Redis Streams through `crates/messaging`. board writes events to an outbox table in the same transaction and a relay publishes them (`events.relay_interval_ms`) and deletes published rows after `events.outbox_retention_days`; user consumes them.

### Persistence

SeaORM over PostgreSQL, MySQL or SQLite. Schemas are managed by Flyway SQL in `migrations/<service>/<database>`, applied by `scripts/db/migrate.sh` before a deploy (not by the services). Each service has its own database URL (`APP__DATABASE__URL`).

## Dependency conventions

- All versions live in `[workspace.dependencies]` in the root `Cargo.toml`; crates use `{ workspace = true }`. Note the date versions were last checked there.
- Licenses of dependencies must be on the `deny.toml` allow list (permissive only).

## Repo conventions

- Changes reach `main` only through a pull request: work on a branch, open a PR, and merge it (rebase) once CI passes. `main` is protected: a PR is required, the `check`, `deny`, `deploy-config` and `sonar` checks must pass, and force-pushes are refused, for admins too.
- No AI attribution lines (`Co-Authored-By: Claude ...`, "Generated with ...") in commits, PRs or issues.
- Public text (README, docs, AGENTS.md, code and config comments, script messages, commit messages) is in English. Only `.local/` (the owner's notes) is in Korean.
- Where the code trades a best practice for cost, it says so and marks it as a compromise in the docs.
