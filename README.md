# <img src="docs/assets/logo.svg" width="32" height="32" alt="" align="top" /> microservices-blueprint-rust

A Rust starter kit for microservices, written for learners: user and board
services with axum, SeaORM and RabbitMQ (or Redis Streams), behind an Envoy
edge proxy (Gateway API + Envoy Gateway on Kubernetes, plain Envoy on fly.io
and locally).
It follows best practices by default. Where it trades them for cost (three
small fly.io machines, the machine cap of fly.io's Free plan), the code and
docs say so and mark it as a compromise.

**New here? Follow the [runbook](docs/runbook.md)**: every step from
installing tools to a fly.io deployment, with a command to check each one.

## Layout

| Path | What |
| --- | --- |
| `crates/core` | profile config, secrets wrapper, logging, HTTP helpers, Prometheus metrics, shutdown |
| `crates/query` | checked inputs of list queries (page, date range, search text, sort) and the page they answer with |
| `crates/storage` | object storage: Supabase Storage, or S3 and S3-compatible stores |
| `crates/core-db` | SeaORM connection (PostgreSQL, MySQL, SQLite) |
| `services/user` | members, notifications, mail, web push, account recovery, password reset, email verification; hosts the auth module |
| `services/user/auth` | auth module (`user-auth`): sign-in, JWT, JWKS; talks to user only through ports, so it can become its own service ([how](services/user/auth/README.md)) |
| `services/board` | posts and comments, outbox relay, commands and queries split in the application layer (CQRS on one database), author nicknames from a copy of user's member data kept from its events (Event-Carried State Transfer), post search from an OpenSearch index kept from board's events (optional); refuses writes from withdrawn members |
| `services/<svc>/contracts` | names and payloads of the events the service publishes; all that another service may depend on |
| `deploy/envoy` | edge proxy config template (fly.io, local), rendered by `scripts/envoy/render.sh` |
| `crates/messaging` | event envelope, AMQP (RabbitMQ) and Redis Streams publishers and consumers |
| `migrations/` | Flyway SQL per service and database |
| `deploy/` | Dockerfile, compose (dev, CI), Helm chart with Gateway API, fly.toml, Jenkins, Argo CD |
| `scripts/` | deploy, migration, key generation and image build scripts |
| `frontend/` | Next.js front end, a git submodule ([microservices-blueprint-frontend](https://github.com/paracosmos/microservices-blueprint-frontend)) |

## Docs

| Document | What |
| --- | --- |
| [docs/runbook.md](docs/runbook.md) | step-by-step guide: local, minikube, fly.io, CI/CD |
| [docs/add-service.md](docs/add-service.md) | adding a service from the template: generate, then write the domain |
| [docs/learn-ddd-patterns.md](docs/learn-ddd-patterns.md) | learning guide: where the code uses DDD and design patterns, and where it differs from the textbook |
| [docs/deploy-fly.md](docs/deploy-fly.md) | fly.io layout and compromises |
| [docs/deploy-k8s.md](docs/deploy-k8s.md) | Helm chart and local Kubernetes |
| [docs/deploy-micro.md](docs/deploy-micro.md) | rolling deploy to two 1 GB nodes behind a load balancer, certificate renewal |
| [docs/observability.md](docs/observability.md) | logs, traces, metrics, error tracking adapters |

## Clone

The front end is a git submodule in `frontend/`. Clone with it:

```sh
git clone --recurse-submodules https://github.com/paracosmos/microservices-blueprint-rust.git
git submodule update --init --remote   # in an existing clone; --remote takes the latest main
```

## Run

Requirements: Rust via rustup (the toolchain is pinned in `rust-toolchain.toml`).

```sh
cargo build --workspace
cargo test --workspace
docker compose -f deploy/compose/dev.yml up -d --wait   # PostgreSQL, RabbitMQ, Redis, Envoy (:8080)
scripts/e2e/smoke.sh                                    # with user and board running: end-to-end checks (needs jq)
```

Running both services behind Envoy and calling the API is covered in
[runbook section 3](docs/runbook.md#3-run-locally).
With the `local` profile each service also serves its OpenAPI document at
`/v3/api-docs` and Swagger UI at `/swagger-ui/` (user on 8082, board on 8083).

## Choose a deploy target

The images and the settings are the same everywhere, so pick the target that
fits you. The shared settings are listed once in `.env.prod.sample`; each
target adds only its own in `deploy/<target>/`.

| Target | Cost | You need | Difficulty | Verified end to end |
| --- | --- | --- | --- | --- |
| [minikube](docs/deploy-k8s.md) | Free, on your machine | Docker, minikube, kubectl, helm | Medium | Yes |
| [fly.io](docs/deploy-fly.md) | $1 trial credit for 7 days without a card, $5 a month with one; one machine is $2.19 a month[^fly] | fly.io account, hosted PostgreSQL, Redis and RabbitMQ (free plans) | Easy: fork, one repository secret, one workflow | Yes |
| [Oracle Cloud, k3s](docs/deploy-micro.md) | Free within Always Free[^oracle]: two 1 GB machines and one 10 Mbps load balancer | Oracle account with a card for verification, two machines with k3s, a load balancer, a domain | Hard: the machines and the network are set up by hand | Yes: serves this project, rolling deploy from GitHub Actions |
| AWS | Not worked out | - | - | No: a candidate for later, nothing here supports it yet |

[^fly]: [Free plan](https://docs.fly.io/about/free-plan.md), [pricing](https://docs.fly.io/about/pricing.md) (checked 2026-12-17). Details: [deploy-fly.md](docs/deploy-fly.md).
[^oracle]: [Always Free resources](https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier_topic-Always_Free_Resources.htm) (checked 2026-12-17). Oracle may reclaim idle machines.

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
- Admin screens. Access tokens carry a `role` claim for admins
  (scripts/db/grant-admin.sh or a startup bootstrap, see the runbook, Admin
  accounts). Admin API so far: search, suspend and withdraw members, publish terms,
  find, hide and delete posts, find and delete comments and files, and the audit logs of those changes.

Written but not yet verified end to end:

- Google and GitHub sign-in against real provider accounts (unit tests only).

## License

[MIT](LICENSE).
