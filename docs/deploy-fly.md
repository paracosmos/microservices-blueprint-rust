# fly.io deployment runbook

## Layout

| App | Exposure | Contents | Machine policy |
|---|---|---|---|
| `mbr-edge` | Public (`https://mbr-edge.fly.dev`) | Envoy: routing, JWT verification, `x-user-id` injection, CORS (`deploy/envoy`) | Stops when idle, starts on request |
| `mbr-user` | Private (Flycast `mbr-user.flycast`) | REST :80 (with sign-in, tokens, JWKS), event consumer (RabbitMQ) | One always on (keeps the consumer running) |
| `mbr-board` | Private (Flycast `mbr-board.flycast`) | REST :80, outbox relay | Stops when idle |

- Region: `nrt` (Tokyo). fly has no Seoul region.
- Machines: one `shared-cpu-1x` 256MB machine per app (`--ha=false`), three in total.
- Images: user and board share `deploy/docker/Dockerfile` through the `PACKAGE`/`BIN` build arguments. The edge uses `deploy/envoy/Dockerfile` (the official distroless Envoy image plus the rendered config). `fly deploy` builds on fly's remote builder (amd64), so no local Docker is needed.
- The layout matches local and K8s (Envoy + user + board). Using the platform proxy (Envoy) instead of a gateway application gives all three environments the same entry structure.
- Trade-off (cost): a single edge machine is a single point of failure. On K8s, Envoy Gateway can run replicas.

## Cost and trial limits

Three machines are not "three free machines". Three is the fly.io Free plan's machine cap, and the size this repository chose to keep the cost low. The figures below follow the official fly.io documentation (checked 2026-12-09)[^free][^price].

| State | Credit | Limits |
|---|---|---|
| No card | One-time $1, expires after 7 days | Machines are stopped every 5 minutes of running (even with autostop off, and private machines too). A machine without autostart does not start again on a request. After the credit runs out or 7 days pass, no new resources can be created |
| Card on file | $5 a month | No 5-minute limit. Up to three machines. Above $5 the account switches to pay-as-you-go and **the whole month's usage** is billed at list price |

Unit price: `shared-cpu-1x` 256MB is $2.19 a month (billed per second, prices from 2026-10-01)[^price]. Regional surcharges are not listed as numbers in the public table, so the real Tokyo (nrt) price may differ.

Expected cost (**estimate**, from the base price above, traffic excluded):
- user, one machine always on: about $2.19/month
- edge and board mostly stopped: extra for the time they run. Learning-level traffic likely stays under $5 (estimate)
- all three always on: about $6.57/month. That is above $5, so the whole month is billed

On a trial (no card), this layout does not run for long. user is meant to run all the time; once fly stops it after 5 minutes, the next request starts it again (a cold start of a few seconds). To keep it running, add a card. When only testing, start, check, and stop right away ([runbook 5-5](runbook.md#5-5-stop-the-machines-after-testing-stop-the-cost)).

## Prerequisites

1. `brew install flyctl`, then `fly auth login`
2. Two Supabase projects (user, board) in the Tokyo region. Session pooler (5432) connection strings.
3. A free Redis Cloud database (Tokyo recommended). Its connection URL. It holds sessions, sign-in counts, and recovery and password reset codes.
4. A free CloudAMQP instance (Seoul or Tokyo). Its AMQP URL (`AMQP_URL`); the event broker.
5. Recommended: Grafana Cloud (traces and logs, OTLP). Optional: Sentry (errors), Bonsai (OpenSearch logs).
6. `cat .env.prod.sample deploy/fly/env.sample > .env.prod`, then fill it in. `.env.prod` is not committed.
7. Optional: to deploy to a fly account other than the signed-in one, set `FLY_API_TOKEN` in `.env.prod` (quoted, since the token contains a space).

The shared settings are listed once, in `.env.prod.sample`, the same file in the Kotlin repository; `deploy/fly/env.sample` adds what only fly.io needs. Only the value of `FLY_APP_PREFIX` differs. The marks in the list say which service gets a key, and `scripts/fly/deploy.sh` reads them. A feature only one runtime has keeps its keys in both files, behind a flag that is off by default. Mail (`APP__MAIL__*`, `RESEND_API_KEY`, `GMAIL_*`, `APP__NOTIFICATION__POST_URL_BASE`; runbook 3-5d) and web push (`APP__PUSH__*`, `VAPID_*`) go to user in both; the SES keys are not used to send by either yet. File storage goes to board (`APP__STORAGE__*`) and, for profile photos, to user (`USER_STORAGE__*`) in both.

## Deploy

```sh
scripts/fly/deploy.sh          # migrations -> secrets -> user, board, edge in that order
scripts/fly/deploy.sh edge     # one app only
```

- board stops when idle. The request that wakes it waits: the edge retries board for up to 60 s (`ENVOY_BOARD_TIMEOUT`). Reads, except administrators', retry on 502/503 and refused connections; writes retry only when board never got them, so a write that wakes board can get Fly Proxy's 502/503 and the client retries it.
- user never stops on its own but still auto-starts, since the trial account stops every machine after 5 minutes.

What the script does:

1. `fly apps create` if the app does not exist
2. Flyway migrations with `scripts/db/migrate.sh` (the local `flyway` CLI, or the `flyway/flyway` Docker image if missing)
3. Secrets with `fly secrets import --stage` (applied on the next deploy). user and board run with the Alloy sidecar, so the script also names each secret in the app container's config; a secret added later with `fly secrets set` alone never reaches the app, so change `.env.prod` and run the script again
4. user and board get private addresses only, with `--no-public-ips --flycast`
5. user's JWT signing key comes from `APP__AUTH__JWT__PRIVATE_KEY_PEM` in `.env.prod` when set; otherwise `scripts/gen-jwt-keys.sh` creates it in `.keys/` and reuses it. user publishes the public key as JWKS, so the edge holds no signing key
6. The edge renders its Envoy config with `scripts/envoy/render.sh`. The upstreams are `<prefix>-user.flycast` and `<prefix>-board.flycast`, CORS comes from `CORS_ALLOWED_ORIGINS`. The config is baked into the image and deployed. COMPROMISE: with `EDGE_CLIENT_SECRET` set (per-user rate limits behind a front end, [runbook](runbook.md)), that secret is plain text in the edge image, since a static Envoy config cannot read the environment; only the fly organization can pull the image

`TAG=<tag> SKIP_BUILD=1 scripts/fly/deploy.sh` deploys images built earlier instead (`registry.fly.io/<prefix>-{user,board}:<tag>`, pushed with `fly deploy --image`); the edge is still built on fly's remote builder.

### From GitHub Actions

`.github/workflows/fly.yml` (run by hand from the Actions tab) builds the user and board images on an amd64 runner, tests them in 256MB containers behind Envoy (`scripts/e2e/images.sh`), deploys them with `SKIP_BUILD=1` and runs `scripts/e2e/smoke.sh` against the edge. It reads the repository secret `ENV_PROD` (below) and, for the smoke test with mail on, the optional `SMOKE_EMAIL` ([runbook 3-5k](runbook.md#3-5k-email-verification)). Put `APP__AUTH__JWT__PRIVATE_KEY_PEM` in it, since `.keys/` does not persist on a runner and a new key signs everyone out. Steps: [runbook 5-7](runbook.md#5-7-deploy-from-a-fork-github-actions).

If an app name is taken, change `FLY_APP_PREFIX` in `.env.prod`. The edge config follows the prefix.

## Scheduled purge

fly.io has no CronJob, so `.github/workflows/purge-withdrawn.yml` deletes members past the withdrawal retention every day (runbook 3-5d). It needs the repository secret `ENV_PROD` holding the whole `.env.prod`, with `FLY_API_TOKEN` and `APP__ADMIN__JOB_TOKEN` set:

```sh
gh secret set ENV_PROD < .env.prod
```

COMPROMISE: one secret carries every fly setting, so the repository's settings stay one file. A tighter setup keeps only an app-scoped token (`fly tokens create deploy -a <prefix>-user`) and the job token as separate secrets.

## Check

```sh
EDGE=https://mbr-edge.fly.dev
curl -s $EDGE/health/ready
curl -s -X POST $EDGE/api/v1/users -H 'content-type: application/json' \
  -d '{"email":"a@example.com","password":"correct-horse-battery","nickname":"alice"}'
curl -s -X POST $EDGE/api/v1/auth/signin -H 'content-type: application/json' \
  -d '{"email":"a@example.com","password":"correct-horse-battery"}'
fly logs -a mbr-edge
```

## Known limits

- CloudAMQP's free plan (Loyal Lemming) runs LavinMQ, not RabbitMQ: AMQP 0-9-1 with TLS, but no quorum queues, so the fly profile sets `events.amqp.queue_type: classic`. Limits: 40 connections, 200 queues, 20,000 queued messages and 2 million messages a month ([pricing](https://www.cloudamqp.com/pricing)). Each user and board machine holds two connections (one publishes, one consumes), and the topology uses two queues per consumer group plus a dead-letter queue per stream, eight in all (`board.events` for user and for board's search indexer, `user.events` for board). A RabbitMQ plan only changes the URL and the queue type.
- Each consumer declares its queues: user's for `board.events`, board's for `user.events`, and with search on, board's indexer's for `board.events`. Until a consumer has run once, the broker returns the other service's events as unroutable and they wait in that service's outbox (no loss; a warning each second). board stops when idle; member events then wait in its queue and apply when it starts. Switching a running system from Redis Streams does not move entries still pending in the old stream: let user drain them first, or keep `EVENTS_PROVIDER=redis`.
- The free Redis Cloud plan has no TLS, so `redis://` crosses the internet (a trade-off). Moving to a paid plan or ElastiCache only changes the URL to `rediss://`.
- The Supabase connection uses `sslmode=require` (encrypted, certificate not verified). `verify-full` needs the Supabase CA certificate.
- board has a cold-start delay on the first request.
- The migration script assumes passwords have no URL special characters (no percent-decoding).

[^free]: fly.io, Free plan: https://docs.fly.io/about/free-plan.md
[^price]: fly.io, 2026 Pricing Update (effective 2026-10-01, shared-cpu-1x 256MB $2.19/month): https://fly.io/pricing-update/ · price table: https://fly.io/docs/about/pricing/
