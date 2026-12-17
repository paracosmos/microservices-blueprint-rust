# Adding a service

`scripts/new-service.sh` adds a working service from `templates/service`, so a new service starts with the same layers, checks and wiring as board and user, and you write the domain.

## 1. Generate

```sh
scripts/new-service.sh shop 8084
```

The name is 2 to 20 lowercase letters and digits, starting with a letter; it becomes the crate prefix, the binary, the Helm key, the database and the compose service. The port is the service's HTTP port. The script refuses (exit 2, nothing changed) a reserved or existing name, a port in use, and a route that would overlap another service's. It needs `rustfmt`.

What it adds:

| Path | What |
|---|---|
| `services/<name>/{contracts,domain,application,adapters,app}` | The crates, in the layers of [AGENTS.md](../AGENTS.md), and `config/` with every profile |
| `migrations/<name>/{postgresql,mysql,sqlite}/V1__init.sql` | The sample table, the outbox and `admin_audit_log` |
| `deploy/fly/<name>.toml` | The fly app |
| root `Cargo.toml` | The workspace members and the path dependencies |
| `deploy/helm/blueprint/values.yaml` | The service: routes, Secret, migrations, resources |
| `deploy/oracle-k3s/values.yaml` | `enabled: false`: the Micro nodes need a database, a Secret and memory first |
| `deploy/envoy/envoy.yaml.tmpl`, `scripts/envoy/render.sh` | The routes, the token rule, the cluster and its defaults |
| `deploy/compose/dev.yml`, `deploy/compose/initdb/01-databases.sql` | The service, its migration, the edge's host, the role and the database |
| `.github/workflows/fly.yml` | The name in the build matrix |

The lines go before the `new-service:` markers in those files; keep the markers. The role and the database are made only when the PostgreSQL volume is new: on an existing one, create them by hand or recreate the volume (`docker compose -f deploy/compose/dev.yml down -v`, which drops the local data).

Then check it:

```sh
cargo test -p shop-contracts -p shop-domain -p shop-application -p shop-adapters -p shop-app
scripts/ci/check-services.sh && scripts/ci/check-core.sh && scripts/ci/check-edge.sh && scripts/envoy/test-limits.sh
```

Expected: the tests pass and each check ends with `all passed`. The app test writes `openapi/<name>.json`, the service's OpenAPI document: commit it ([openapi.md](openapi.md)). `TEST_POSTGRES_URL` and `TEST_MYSQL_URL` run the adapter tests on those databases too (runbook 2).

## 2. What the sample does

The sample is an `Item` with a name, owned by the member who created it. Replace it with your domain; keep the shape.

| Endpoint | Who | What |
|---|---|---|
| `POST /api/v1/<name>/items` | member | Creates an item; 201 with `Location`. 403 for a withdrawn member, 503 when Redis does not answer. Honors `Idempotency-Key` |
| `GET /api/v1/<name>/items` | anyone | Pages active items: `page`, `size`, `from`, `to`, `sort` (`createdAt`, `name`) |
| `GET /api/v1/<name>/items/{id}` | anyone | One active item; 404 once deleted |
| `GET /api/v1/admin/<name>/items` | admin | Pages all items: `q` (name contains), `status` (`active`, `deleted`) |
| `DELETE /api/v1/admin/<name>/items/{id}` | admin | Soft delete, its audit entry and its event in one transaction; 404 if missing or deleted |
| `GET /api/v1/admin/<name>/audit` | admin | The service's audit log |

Each layer shows one pattern:

| Crate | File | Pattern |
|---|---|---|
| `domain` | `lib.rs` | A value type that checks its rule (`ItemName::parse`) and no I/O |
| `application` | `commands.rs` | A command use case: the domain rule, the member check, the change and its outbox event through one port (`ItemStore`) |
| `application` | `queries.rs` | A query use case: views and pages, never a change; the admin use case checks the caller first |
| `adapters` | `db.rs` | SeaORM: the change and the outbox row in one transaction; the admin change adds `blueprint_db::audit::append` |
| `adapters` | `read_db.rs` | Paging in the database (`blueprint_query`), never in memory |
| `adapters` | `http.rs`, `admin_http.rs` | axum handlers, problem responses, OpenAPI (`utoipa`) |
| `adapters` | `members.rs` | The withdrawal check in Redis (`blueprint_core::revocation`) |
| `contracts` | `lib.rs`, `tests/samples` | The event names and payloads, and the sample JSON consumers test against |
| `app` | `main.rs` | Settings, wiring, readiness, the outbox relay and shutdown |

## 3. Replace the sample

1. `domain`: your types and rules, with their unit tests.
2. `application`: your commands and queries and their ports; tests use the doubles in `testing`.
3. `migrations/<name>/*/V1__init.sql`: your tables in all three dialects. Keep the outbox and `admin_audit_log` sections as they are (`scripts/ci/check-service-template.sh` compares the audit table with user's). Change it later only by adding a new `V<n>__*.sql`.
4. `adapters`: the entities in `tables.rs`, then the ports. The tests in `db.rs` run on every configured database.
5. `contracts`: your events and their sample JSON, or drop the crate and the relay if the service publishes nothing.
6. The routes, in the chart's `values.yaml` and in `envoy.yaml.tmpl` together (`scripts/envoy/test-limits.sh` fails when they differ).

Admin routes stay under `/api/v1/admin/<name>`: the edge requires a token there and passes the role, and the handlers take `AdminUser` and check the withdrawal list. The role comes from the token; only user, which owns it, reads it again from its database. A route of another service must neither equal nor start with your paths, because the static edge takes the first match.

### Idempotent writes

The app adds the `Idempotency-Key` middleware ([idempotency.md](idempotency.md)) for the routes in `idempotency.routes` of `config/default.yaml`; the sample lists its create route. List every POST whose duplicate would hurt (a second order, a second payment), with its axum path template, and keep the list the same in every profile. The app test `idempotency_routes_are_the_same_everywhere_and_documented` fails when a listed route is not in the OpenAPI document. Set `required: true` once every client sends the key.

## 4. Consuming another service's events

The template only publishes. To consume, depend on the publisher's `contracts` crate (and nothing else of it), add an `EventHandler` in `adapters/src/events.rs` and run `blueprint_messaging::consume` with a `Subscription` in `main.rs`. board's `MemberEventHandler` for `user.events` is the example: `services/board/adapters/src/events.rs` and `services/board/app/src/main.rs`.

## 5. What the script leaves to you

These need values only you know, so nothing writes or checks them:

- `scripts/k8s/deploy.sh`: the block that creates `<name>-secrets`, and the database port in `egress_ports`; without it the NetworkPolicy blocks the service's database.
- `.env.prod.sample`, `deploy/minikube/env.sample` and your files made from them: `<NAME>_DATABASE_URL`. A key the service gets unchanged names it in `@for=<name>` (`scripts/ci/check-env.sh`).
- `scripts/fly/deploy.sh`: the app's block (migration, secrets, deploy, the edge's environment).
- `scripts/e2e/images.sh` and its call in `.github/workflows/fly.yml`: the image argument and its variable, before the memory argument, and the port to wait for.
- The Micro nodes: `scripts/micro/node.sh`, `.github/workflows/micro.yml` and `enabled: true` in `deploy/oracle-k3s/values.yaml`.

CI generates two services on every pull request (`scripts/ci/check-service-template.sh`), so a template that no longer builds or passes the checks fails there.
