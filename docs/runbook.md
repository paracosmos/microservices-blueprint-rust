# Runbook: from zero to a fly.io deployment

Written so that someone new can follow it top to bottom, running one command at a time. Every step has the same shape:

- **Run**: commands to paste into a terminal
- **Check**: a command that shows it worked, and the expected result
- **If it fails**: common errors and fixes

Commands assume macOS (Apple Silicon). On Linux, use your distribution's package manager instead of `brew`. Run every command from the repository root (`microservices-blueprint-rust/`).

## Contents

1. [Install tools](#1-install-tools)
2. [Build and test](#2-build-and-test)
   - [2-1. Profiles and configuration](#2-1-profiles-and-configuration)
3. [Run locally](#3-run-locally)
4. [Local Kubernetes (minikube + Helm)](#4-local-kubernetes-minikube--helm)
5. [Deploy to fly.io](#5-deploy-to-flyio)
6. [Local CI/CD (Jenkins, Argo CD)](#6-local-cicd-jenkins-argo-cd)
7. [Troubleshooting](#7-troubleshooting)
8. [Adding a service](#8-adding-a-service)

Ports (you will look these up often):

| Component | HTTP |
|---|---|
| edge (Envoy; Docker when local) | 8080 |
| user (with sign-in, tokens, JWKS) | 8082 |
| board | 8083 |

Requests always go through the edge. The edge verifies the JWT, sets `x-user-id` and forwards to user or board. Before a write, board checks in Redis that the caller has not withdrawn.

---

## 1. Install tools

Install only what you need. Sections 1-1 and 1-2 are enough up to section 3.

### 1-1. Rust (required)

**Run**

```sh
brew install rustup
rustup-init -y
source "$HOME/.cargo/env"
```

**Check**

```sh
rustc --version
```

Expected: `rust-toolchain.toml` pins the version, so the first run inside the repository installs `1.100.1` and prints `rustc 1.100.1 (...)`.

### 1-2. Docker (required: local database, RabbitMQ and Redis)

**Run**: install [Docker Desktop](https://docs.docker.com/desktop/setup/install/mac-install/) and start the app once.

**Check**

```sh
docker version --format '{{.Server.Version}}'
docker compose version
```

Expected: two version lines. `Cannot connect to the Docker daemon` means Docker Desktop is not running.

### 1-3. fly.io CLI (section 5)

```sh
brew install flyctl
fly auth login          # opens a browser. Sign-up works without a card, with trial limits (5-0)
fly auth whoami         # check: prints the signed-in email
```

### 1-4. minikube, kubectl, Helm (section 4)

```sh
brew install minikube kubectl helm
minikube version && kubectl version --client && helm version --short
```

---

## 2. Build and test

**Run**

```sh
cargo build --workspace
cargo test --workspace
```

**Check**: the last lines read `test result: ok.` and there is no `FAILED`. No database, broker or Redis is needed.

Tests come in three layers.

| Layer | What | With | When it runs |
|---|---|---|---|
| Domain and use cases | Rules (sign-up, withdrawal, permissions, no duplicate notifications) | In-memory fake stores | Always |
| Adapters (SQLite) | SeaORM queries and the SQLite migration SQL | In-memory SQLite | Always |
| Adapters (PostgreSQL, MySQL) | The same adapter tests on a real database, with that database's migration SQL | Docker containers | When the variables below are set (always in CI) |

PostgreSQL and MySQL tests create a temporary schema (or database) per test and drop it afterwards.

On MySQL the migrations of user and board create triggers. With binary logging on (the default), set `log_bin_trust_function_creators=1` on the server first, or migrate as a user with `SUPER`: otherwise they stop with error 1419 halfway.

```sh
docker compose -f deploy/compose/dev.yml --profile mysql up -d --wait postgres rabbitmq redis mysql
TEST_AMQP_URL='amqp://blueprint:blueprint@localhost:5672/%2f' \
TEST_POSTGRES_URL=postgres://postgres:postgres@localhost:5432/postgres \
TEST_MYSQL_URL=mysql://root:root@127.0.0.1:3306/mysql \
TEST_REDIS_URL=redis://localhost:6379 \
cargo test --workspace -- --nocapture 2>&1 | grep -c 'backend: mysql'
```

**Check**: a number other than 0 means the tests also ran on MySQL. `TEST_AMQP_URL` is for the AMQP adapter tests and `TEST_REDIS_URL` for the Redis ones (streams, sessions, recovery codes). Add `TEST_AMQP_QUEUE_TYPE=classic` to run the AMQP tests on LavinMQ (CloudAMQP).

**If it fails**: `linker 'cc' not found` -> `xcode-select --install`.

**Images and the smoke test**: build the two service images and run them as containers, with the memory fly gives them, behind Envoy. `scripts/e2e/images.sh` starts a throwaway stack (compose project `blueprint-e2e`, profile `app`, which also migrates), runs `scripts/e2e/smoke.sh` through the edge and removes the stack. It publishes the dev stack's ports, so stop that stack first.

```sh
PUSH=0 REGISTRY=ci scripts/ci/build-images.sh dev user board
scripts/e2e/images.sh ci/mbr-user:dev ci/mbr-board:dev 256m
```

**Check**: the last line reads `all passed`. `scripts/e2e/smoke.sh` alone tests a stack that is already running (`EDGE=https://<prefix>-edge.fly.dev` for fly.io).

### 2-1. Profiles and configuration

Rust has no run profiles like Spring's (Cargo's `profile` is a dev/release build setting, something else). So `crates/core/src/config.rs` implements them.

| Spring | This repository |
|---|---|
| `SPRING_PROFILES_ACTIVE` | `APP_PROFILE` (one of `local`, `k8s`, `fly`) |
| `application.yml` | `services/<service>/config/default.yaml` (always read) |
| `application-<profile>.yml` | `services/<service>/config/<profile>.yaml` |
| Environment overrides | `APP__<SECTION>__<KEY>` (two underscores) |

Read order (later wins): `default.yaml` -> `<APP_PROFILE>.yaml` -> `APP__` environment variables.

- `APP_PROFILE` has no default. A production machine that forgets it fails to start instead of quietly running as `local`.
- `cargo run` and `cargo test` get `APP_PROFILE=local` from `.cargo/config.toml`. A value already set in the shell is not overridden.
- The YAML files are compiled into the binary (`include_str!`). Moving the executable alone is enough, and a YAML change needs a rebuild.
- YAML holds non-secret values only. Secrets such as the database URL, AMQP and Redis URLs and JWT keys come only from the environment (Twelve-Factor "config in the environment")[^12fconfig].
- The services do not read `.env` files. Use `export`, direnv, fly secrets or Kubernetes Secrets.

**Example 1. Plain run (local profile)**

```sh
cargo run -p board-app
```

Near the first log line you see `starting board profile=local`.

**Example 2. Override one key**

To change `telemetry.log.filter`, replace the dots with `__` and prefix `APP__`.

```sh
APP__TELEMETRY__LOG__FILTER=debug cargo run -p board-app
```

**Example 3. Run with another profile**

```sh
cargo build --release -p board-app
APP_PROFILE=k8s APP__DATABASE__URL=postgres://board:board@localhost:5432/board \
  APP__EVENTS__AMQP__URL=amqp://blueprint:blueprint@localhost:5672/%2f \
  APP__EVENTS__REDIS__URL=redis://localhost:6379 ./target/release/board
```

The `k8s` and `fly` profiles do not start if any secret is missing.

**Example 4. Run without a profile**

```sh
cargo build -p board-app && env -u APP_PROFILE ./target/debug/board
```

Expected: it stops with `APP_PROFILE is not set; use one of: local, k8s, fly` (intended).

**No database URL (SQLite, local only)**

With the `local` profile and no `APP__DATABASE__URL`, the service creates and uses `.data/<service>.sqlite`, much like Spring Boot's embedded database (H2). The service applies the SQL in `migrations/<service>/sqlite/` itself. At startup it warns:

```
WARN APP__DATABASE__URL is not set: using the local SQLite fallback (local profile only)
```

The `k8s` and `fly` profiles refuse to start without a database URL: quietly replacing a missing production setting with SQLite would lose data. `.data/` is not committed; delete it to start over.

---

## 3. Run locally

Run the two services (user, board) in a terminal each. RabbitMQ, Redis and the edge (Envoy) run in Docker. Pick one database:

- **SQLite (default, no setup)**: leave `APP__DATABASE__URL` unset and skip 3-2.
- **PostgreSQL (as in production)**: create the schemas in 3-2 and set `APP__DATABASE__URL` per service in 3-4.

### 3-1. Start PostgreSQL, RabbitMQ, Redis and Envoy

**Run**

```sh
docker compose -f deploy/compose/dev.yml up -d --wait
```

**Check**

```sh
docker compose -f deploy/compose/dev.yml ps
```

Expected: `postgres`, `rabbitmq` and `redis` are `healthy`, `envoy` is `Up`. The RabbitMQ management UI is at http://localhost:15672 (blueprint / blueprint). `envoy-config` renders the Envoy config (`deploy/envoy/envoy.yaml.tmpl`) once and exits, so it may be missing from the list.

Inside its container, Envoy calls user (8082) and board (8083) on your machine through `host.docker.internal`. Until the services run, API calls on 8080 return 503.

Each service has its own database (`user`, `board`). The local-only user names and passwords are in `deploy/compose/initdb/01-databases.sql`.

### 3-2. Create the schemas (Flyway, PostgreSQL only)

**Run**

```sh
docker compose -f deploy/compose/dev.yml --profile migrate run --rm migrate-user
docker compose -f deploy/compose/dev.yml --profile migrate run --rm migrate-board
```

**Check**: each prints `Successfully applied 1 migration` or `Schema "public" is up to date`.

The migration SQL is `migrations/<service>/postgresql/V1__init.sql`. To change a schema, do not edit an applied file; add a new `V2__description.sql`.

### 3-3. Create the JWT keys

user signs tokens with the private key. user publishes the public key at `/.well-known/jwks.json`, and Envoy fetches it to verify tokens.

**Run**

```sh
eval "$(scripts/gen-jwt-keys.sh)"
```

**Check**

```sh
echo "${APP__AUTH__JWT__PRIVATE_KEY_PEM%%\\n*}"
```

Expected: `-----BEGIN PRIVATE KEY-----`. The key files go to `.keys/`, which is not committed. Run the `eval` line again in every new terminal.

### 3-4. Run the services (two terminals)

In each terminal, go to the repository root first. `.cargo/config.toml` sets `APP_PROFILE=local`.

```sh
# terminal 1 (user signs tokens, so it needs the key)
eval "$(scripts/gen-jwt-keys.sh)"; cargo run -p user-app
# terminal 2
cargo run -p board-app
```

With PostgreSQL, put the database URL in front of each command.

```sh
# terminal 1
eval "$(scripts/gen-jwt-keys.sh)"; APP__DATABASE__URL=postgres://user:user@localhost:5432/user cargo run -p user-app
# terminal 2
APP__DATABASE__URL=postgres://board:board@localhost:5432/board cargo run -p board-app
```

**Check** (a third terminal)

```sh
for p in 8080 8082 8083; do curl -s localhost:$p/health/ready; echo " <- $p"; done
curl -s localhost:8080/.well-known/jwks.json | jq '.keys[0].kid'
```

Expected: three lines `ok <- 8080`, `ok <- 8082`, `ok <- 8083`, then `"k1"`. The first `cargo run` compiles for a minute or two; if there is no `ok` yet, check again shortly.

**API documentation** (local profile only): each service serves its OpenAPI 3.1 document at `/v3/api-docs` and Swagger UI at `/swagger-ui/`, on its own port: http://localhost:8082/swagger-ui/ (user) and http://localhost:8083/swagger-ui/ (board), the paths springdoc uses. The edge does not route them, and `k8s` and `fly` turn them off (`http.api_docs` in `config/local.yaml`). The documents come from `#[utoipa::path]` attributes on the handlers; a new route needs one and an entry in its module's `ApiDoc`, or the app test that compares documented paths with routed paths fails.

### 3-5. Try the features (through the edge)

The commands below keep earlier results in variables for the next command. Install `jq` with `brew install jq` if needed.

```sh
GW=http://localhost:8080
JSON='content-type: application/json'

# 1) Sign up: prints the new member id
curl -s -X POST $GW/api/v1/users -H "$JSON" \
  -d '{"email":"alice@example.com","password":"correct-horse-battery","nickname":"alice"}'

# 2) Sign in: an access token (signed by user) and a refresh token
TOKENS=$(curl -s -X POST $GW/api/v1/auth/signin -H "$JSON" \
  -d '{"email":"alice@example.com","password":"correct-horse-battery"}')
TOKEN=$(echo "$TOKENS" | jq -r .accessToken)
REFRESH=$(echo "$TOKENS" | jq -r .refreshToken)
echo "${TOKEN:0:20}..."

# 2a) Refresh: a new pair; the old refresh token is spent
TOKENS=$(curl -s -X POST $GW/api/v1/auth/refresh -H "$JSON" -d "{\"refreshToken\":\"$REFRESH\"}")
TOKEN=$(echo "$TOKENS" | jq -r .accessToken)
REFRESH=$(echo "$TOKENS" | jq -r .refreshToken)

# 3) My profile
curl -s $GW/api/v1/users/me -H "authorization: Bearer $TOKEN"

# 4) Write a post and list posts
POST_ID=$(curl -s -X POST $GW/api/v1/posts -H "$JSON" -H "authorization: Bearer $TOKEN" \
  -d '{"title":"hello","content":"first post"}' | jq -r .id)
curl -s "$GW/api/v1/posts"
# Only the author edits (200) or deletes (204) a post; anyone else gets 403, and so does an author who withdrew.
curl -s -X PUT $GW/api/v1/posts/$POST_ID -H "$JSON" -H "authorization: Bearer $TOKEN" \
  -d '{"title":"hello again","content":"edited"}'

# 5) A comment from another account -> notification (board -> RabbitMQ -> user)
#    A comment on your own post makes no notification, so use a second account.
curl -s -X POST $GW/api/v1/users -H "$JSON" \
  -d '{"email":"bob@example.com","password":"correct-horse-battery","nickname":"bob"}'
TOKEN_BOB=$(curl -s -X POST $GW/api/v1/auth/signin -H "$JSON" \
  -d '{"email":"bob@example.com","password":"correct-horse-battery"}' | jq -r .accessToken)
curl -s -X POST $GW/api/v1/posts/$POST_ID/comments -H "$JSON" -H "authorization: Bearer $TOKEN_BOB" \
  -d '{"body":"nice"}'
sleep 3
curl -s $GW/api/v1/users/me/notifications -H "authorization: Bearer $TOKEN"
NOTICE=$(curl -s $GW/api/v1/users/me/notifications -H "authorization: Bearer $TOKEN" | jq -r '.[0].id')
curl -s -o /dev/null -w '%{http_code}\n' -X POST $GW/api/v1/users/me/notifications/read -H "$JSON" \
  -H "authorization: Bearer $TOKEN" -d "{\"ids\":[\"$NOTICE\"]}"
```

Expected: one notification with `"kind":"COMMENT_ON_POST"` and `"readAt":null`, then `204`; listed again, `readAt` has the time it was first read. The list has the latest 50.

Security check: a forged header must be rejected.

```sh
curl -s -o /dev/null -w '%{http_code}\n' $GW/api/v1/users/me -H 'x-user-id: someone-else'
```

Expected: `401`. A members path needs a token, and Envoy removes a client-sent `x-user-id` before checking the JWT. Without that, anyone could pose as another member with one header.

With a token and someone else's id together, the token's owner wins.

```sh
curl -s $GW/api/v1/users/me -H "authorization: Bearer $TOKEN" -H 'x-user-id: someone-else' | jq -r .nickname
```

Expected: `alice`.

A forged role does not make an admin: only the token's `role` claim does (see 3-5b).

```sh
curl -s -o /dev/null -w '%{http_code}\n' -X DELETE $GW/api/v1/admin/posts/$POST_ID \
  -H "authorization: Bearer $TOKEN" -H 'x-user-role: admin'
```

Expected: `403`. An admin's token gets `204` and the post is gone for everyone. An admin who withdrew gets `403` too, and `503` is answered when board cannot reach Redis.

Sign-out ends the refresh token's session; refreshing with it afterwards is 401.

```sh
curl -s -o /dev/null -w '%{http_code}\n' -X POST $GW/api/v1/auth/signout -H "$JSON" -d "{\"refreshToken\":\"$REFRESH\"}"
curl -s -o /dev/null -w '%{http_code}\n' -X POST $GW/api/v1/auth/refresh -H "$JSON" -d "{\"refreshToken\":\"$REFRESH\"}"
```

Expected: `204`, then `401`.

Password change (accounts with a password): the current password is checked, then a member with TOTP on sends a fresh code in `X-MFA-Code` (3-5i), the new one needs 15 to 128 characters, and every refresh session of the member ends, so each device signs in again. Wrong current passwords are limited like sign-in: more than 5 in 15 minutes per member answers 429.

```sh
curl -s -o /dev/null -w '%{http_code}\n' -X POST $GW/api/v1/auth/password -H "$JSON" -H "authorization: Bearer $TOKEN" \
  -d '{"currentPassword":"correct-horse-battery","newPassword":"a-brand-new-passphrase"}'
```

Expected: `204`; a wrong current password is `403` with type `urn:blueprint:problem:wrong-password`, a missing or wrong one-time code `403` with type `urn:blueprint:problem:mfa-code-required` or `urn:blueprint:problem:mfa-code-wrong`, a new password outside 15 to 128 characters `400`, an OAuth-only account `409`. `503` means the password changed but other sessions could not be ended: sign out on other devices. Access tokens already issued stay valid until they expire (`auth.jwt.access_ttl_secs`, 15 minutes).

Limits: Envoy allows 20 calls a minute to `/api/v1/auth/*`, as many to each recovery and password reset path (3-5d, 3-5j), and 5 sign-ups a minute per client address (`ENVOY_AUTH_RATE_PER_MINUTE`, `ENVOY_SIGN_UP_RATE_PER_MINUTE`; Helm `services.user.routes.<name>.perMinute`), then answers 429. user also locks an email for the rest of a 15-minute window after more than 5 sign-in attempts without a success. Passwords need 15 to 128 characters (NIST SP 800-63B-4).

Behind a front end that calls for its users (the Next.js BFF), the edge sees one address for everyone, so all users would share these limits. `EDGE_CLIENT_SECRET` fixes that: the front end sends it in `x-edge-client-secret` and the user's address in `x-edge-client-ip` (an IPv6 address as its /64), and the edge then counts per user. The edge believes the address only with the right secret; without it, or with a wrong one, a request counts by its connection's address, so a forged address gains nothing. The edge removes both headers before the services. This is the shared-secret header AWS recommends between [CloudFront and a load balancer](https://docs.aws.amazon.com/AmazonCloudFront/latest/DeveloperGuide/restrict-access-to-load-balancer.html).

- Turn on: generate a value (`openssl rand -base64 32 | tr '+/' '-_' | tr -d '='`), set it at the edge first (`.env.prod` or `.env.k8s` and deploy; other clusters: [deploy-k8s.md](deploy-k8s.md#trusted-client-address)), then as `EDGE_CLIENT_SECRET` in the front end. An edge from before this feature would pass the headers on to the services.
- Check: a wrong secret raises no error, the limits just stay shared. Put `x-edge-client-secret: <value>` and `x-edge-client-ip: 192.0.2.1` in a file only you can read and send 21 quick `POST /api/v1/auth/refresh` with `curl -H @<file>` (a secret on the command line ends up in the shell history) straight to one Envoy: the 21st answers 429, and one with `192.0.2.2` does not. Through a load balancer the calls spread over the replicas.
- Rotate: set the new value at the edge, then in the front end. Between the two the limits are shared again; nothing fails.
- COMPROMISE: each Envoy counts on its own, so N replicas allow up to N times the limit. A global limit needs Envoy's rate limit service with Redis; the email lock in user is shared by all replicas and covers password guessing.
- `scripts/envoy/test-limits.sh` tests all of this with real requests.

### 3-5a. Turn on Google and GitHub sign-in (optional)

Both are off by default. Off means no keys are needed and `/api/v1/auth/oauth/*` returns 404. Turned on with a key missing, user fails at startup, not at the first sign-in.

| Provider | Turn on with | Also required (user does not start if any is empty) |
|---|---|---|
| Google | `APP__AUTH__OAUTH__GOOGLE__ENABLED=true` | `..._CLIENT_ID`, `..._CLIENT_SECRET`, `..._REDIRECT_URI` |
| GitHub | `APP__AUTH__OAUTH__GITHUB__ENABLED=true` | `..._CLIENT_ID`, `..._CLIENT_SECRET`, `..._REDIRECT_URI` |

Register the app with the provider (both are free):

- GitHub: Settings > Developer settings > OAuth Apps > New OAuth App. Homepage URL is the web front end origin (`http://localhost:3000` locally). Authorization callback URL is `<web origin>/api/auth/oauth/github/callback`. Leave Enable Device Flow off. After saving, copy the Client ID and press "Generate a new client secret". An OAuth app can list several callback URLs, but create one app per environment (local, production) so each environment has its own secret.
- Google: in the Google Cloud console, set up the OAuth consent screen (in Testing mode only the listed test users can sign in), then Credentials > Create credentials > OAuth client ID > Web application. Add `<web origin>/api/auth/oauth/google/callback` to Authorized redirect URIs (one client can list several).
- The front end starts the sign-in, so the redirect URI is a front-end address. Set the same value in `REDIRECT_URI`. To let more than one client use the same provider app (for example the web front end and a native app), list them separated by commas: the first is the default, and a request names another in `redirectUri`, which must match an entry exactly (RFC 9700 section 4.1.3). Put the same client id in the web front end (`AUTH_GOOGLE_CLIENT_ID`, `AUTH_GITHUB_CLIENT_ID` in `apps/web/.env.local` or the hosting settings). The client secret stays on the back end.
- The front end sends a `state` and a PKCE challenge (S256) to the provider, checks the `state` on the way back, and posts the `code` with the PKCE verifier:

```sh
curl -s -X POST $GW/api/v1/auth/oauth/github -H "$JSON" \
  -d '{"code":"<code from the provider>","codeVerifier":"<the PKCE verifier>"}'
# PKCE is required
```

- Google identifies the member by the ID token. GitHub has no ID token for OAuth apps, so user reads the numeric account id (`GET /user`) and the primary verified email (`GET /user/emails`, scope `user:email`) with the access token, and keeps no GitHub token.
- Members who signed in with Apple lose that sign-in: migration V7 removes the Apple identities, and they use email and password or another provider.
- Sign-in needs a verified provider email; without one the answer is 401. The member is chosen in this order:
  1. The member this provider identity is linked to.
  2. The active account with the same email, when that account's email is verified too (`users.email_verified_at`, migration V8): it was created by a provider sign-up, or linked a provider with the same email. The identity is linked and the member signed in, as Auth0, Firebase and Keycloak do for verified emails.
  3. The active account with the same email whose email was never verified, such as an email and password sign-up that did not confirm its mail yet (3-5k): nothing is linked. The answer is 409 with `provider` and `linkToken`; the identity waits 10 minutes in Redis (`auth:link:<hash>`). Signing in to that account with `{"email", "password", "linkToken"}` links it, and the token answer names it in `linkedProvider`. Linking it automatically would let whoever registered the address first share the provider account: the "pre-account hijacking" attacks (Sudhodanan and Paverd, USENIX Security 2022; OWASP Authentication Cheat Sheet).
  4. A withdrawn account that still holds the email: 409 without `linkToken`, nothing is linked.
  5. Otherwise a new member, with the email marked verified.
- A signed-in member manages the providers:

```sh
curl -s $GW/api/v1/auth/identities -H "Authorization: Bearer $TOKEN"
# {"password":true,"emailVerified":true,"providers":["github"],...}
curl -s -X POST $GW/api/v1/auth/oauth/google/link -H "Authorization: Bearer $TOKEN" -H "$JSON" \
  -d '{"code":"<code>","codeVerifier":"<verifier>","redirectUri":"<the callback>"}'
# 204; 409 if that Google account belongs to another member or another Google account is linked
curl -s -X DELETE $GW/api/v1/auth/identities/github -H "Authorization: Bearer $TOKEN"
# 204; 409 when it is the last way to sign in (no password, no other provider)
```

- A member who signed up with a provider adds an email and password sign-in (the `local` identity) the same way: a code mailed to the account address proves the mailbox, then the password is set. The member stays signed in, the email counts as verified and a notice mail follows. A member with TOTP on also sends `X-MFA-Code`.

```sh
curl -s -X POST $GW/api/v1/auth/identities/local/code -H "Authorization: Bearer $TOKEN"
# 202; 409 when a password exists, 429 while the last code is under a minute old
curl -s -X POST $GW/api/v1/auth/identities/local -H "Authorization: Bearer $TOKEN" -H "$JSON" \
  -d '{"code":"<code from the mail>","password":"a-brand-new-passphrase"}'
# 204; 400 for a wrong or expired code or a password outside 15 to 128 characters,
# 423 right after a password reset, 409 when a password exists
```

- Linking while signed in may use a provider account with another email; it verifies the account email only when the emails match.
- Someone who registered another person's email with a password first loses that account once the owner resets the password by mail (3-5j): the reset unlinks every provider of an account whose email was never verified.

Turning one on without keys stops startup and names the missing variables.

```sh
eval "$(scripts/gen-jwt-keys.sh)"; APP__AUTH__OAUTH__GOOGLE__ENABLED=true cargo run -p user-app
# expected (it stops before connecting to the database):
#   auth.oauth.google is enabled but these are not set: APP__AUTH__OAUTH__GOOGLE__CLIENT_ID, ...
```

Put the same names in `.env.prod` (fly) or `.env.k8s` (minikube) and the deploy scripts pass them to user.

### 3-5b. Admin accounts

There is no default admin account and no API that grants the role. Pick one of three ways; the member signs in again (or refreshes) and the access token gets `"role":"admin"`. While MFA is on (`APP__AUTH__MFA__ENABLED`, 3-5i), the token carries the role only once the admin has turned TOTP on: until then the admin signs in as an ordinary member, `GET /api/v1/auth/identities` answers `adminTotpRequired: true`, and the admin app asks to set up TOTP in the member app first. With TOTP on, every sign-in asks for a code before the role is given (OWASP: MFA for administrative accounts). Each refresh decides again, so an admin who turns TOTP off loses the role at the next refresh.

1. Promote a member who has signed up (the usual way, any environment). The script reads the user database URL from `APP__DATABASE__URL` (or a file path for SQLite) and uses `psql`, `mysql` or `sqlite3`, or the database's Docker image when the client is not installed.

   ```sh
   scripts/db/grant-admin.sh alice@example.com                     # APP__DATABASE__URL
   scripts/db/grant-admin.sh alice@example.com .data/user.sqlite   # local SQLite fallback
   scripts/db/grant-admin.sh --revoke alice@example.com
   ```

   Expected: `granted admin to alice@example.com`. An unknown, withdrawn or suspended member prints `no such member: ...` and exits 1. Revoking takes effect at once in user's admin API, and elsewhere when the member's access token expires (`APP__AUTH__JWT__ACCESS_TTL_SECS`, 15 minutes by default); refreshing reads the role again.

   The script reads only `APP__DATABASE__URL`, so the password stays off the command line and out of the shell history. It works in the schema the URL names (`currentSchema` or `options=-c search_path=...`) and requires TLS for a database that is not on this machine. For fly.io (or `.env.k8s`), read just that URL from the env file:

   ```sh
   ( . ./.env.prod; APP__DATABASE__URL="$USER_DATABASE_URL" scripts/db/grant-admin.sh alice@example.com )
   ```

2. Create the first admin at startup, for a fresh deployment. Set both `APP__ADMIN__BOOTSTRAP_EMAIL` and `APP__ADMIN__BOOTSTRAP_PASSWORD` in `.env.prod` or `.env.k8s` (never in the repository) and deploy. user creates that admin only while no admin exists and the email is not a member yet; it never changes an existing member. Only one of the two set, a bad email or a password outside 15 to 128 characters stops user at startup. Then remove the pair: empty both lines and redeploy on Kubernetes; on fly.io also run

   ```sh
   fly secrets unset APP__ADMIN__BOOTSTRAP_EMAIL APP__ADMIN__BOOTSTRAP_PASSWORD -a <prefix>-user
   ```

   because an empty value in `.env.prod` does not remove a secret that is already set; the machines restart without it. On Kubernetes the rollout removes it from the pods. Until the pair is removed, user logs a warning at every start.

3. Local profile only: a seed admin. When the database is on this machine (the SQLite fallback or `localhost`) and has no members at all, user creates `admin@example.com` with a random password and prints it once to stderr, outside the log pipeline:

   ```text
   seed admin admin@example.com password: ...
   ```

   This is a compromise for local development: run on your machine, since a container's stderr ends up in its logs. It is on in `services/user/config/local.yaml` (`admin.local_seed`; `APP__ADMIN__LOCAL_SEED=false` turns it off), and any other profile with it on refuses to start. Lost the password? Run `rm -rf .data` (SQLite) or promote another member with the script.

#### What an admin can do to members

`$ADMIN` is an admin's access token, `$ID` a member's id.

```sh
curl -s -X POST $GW/api/v1/admin/members/search -H "authorization: Bearer $ADMIN" -H "$JSON" \
  -d '{"q":"alice","status":"active","sort":"createdAt,desc"}' | jq
curl -s -o /dev/null -w '%{http_code}\n' -X POST $GW/api/v1/admin/members/$ID/suspend \
  -H "authorization: Bearer $ADMIN" -H "$JSON" -d '{"reason":"spam"}'
curl -s "$GW/api/v1/admin/audit/members?targetId=$ID" -H "authorization: Bearer $ADMIN" | jq
```

Expected: the member, `204`, and one `member.suspend` entry with the reason. `unsuspend` and `withdraw` work the same way.

- A suspended member cannot sign in (403 after the right password, 401 after a wrong one), refresh, reset the password or restore a withdrawn account, and gets no comment mail or push. Posts and comments stay.
- A withdrawn member can restore the account within the retention period, also after an admin withdrew it, and once purged can sign up again with the same email. To keep someone out, suspend and do not withdraw.
- An admin cannot change the own account or another admin here: revoke the role with the script first.
- Every change needs a reason and is kept in `admin_audit_log`, which the database refuses to update or delete. Write no names or contact details in a reason. To remove old entries, the owner of the database drops the triggers first. The script and the startup admin leave no entry, and looking at members is not recorded.
- To shut out an admin at once: revoke the role with the script, then have another admin suspend the member. The first step stops the old token in user's admin API, the second everywhere. Lift the suspension after 17 minutes: the access token lifetime (15 minutes) and the clock skew the edge allows.
- Turn on two-step sign-in (3-5i) for every admin.
- A rollback to a release from before suspensions lets suspended members in until the newer release is back; the data stays.

#### What an admin can do to posts, comments and files

```sh
curl -s "$GW/api/v1/admin/posts?status=visible&q=hello&sort=createdAt,desc" -H "authorization: Bearer $ADMIN" | jq
curl -s -o /dev/null -w '%{http_code}\n' -X POST $GW/api/v1/admin/posts/$POST_ID/hide \
  -H "authorization: Bearer $ADMIN" -H "$JSON" -d '{"reason":"spam"}'
curl -s -o /dev/null -w '%{http_code}\n' -X PUT $GW/api/v1/admin/posts/$POST_ID \
  -H "authorization: Bearer $ADMIN" -H "$JSON" -d '{"title":"New title","content":"New text"}'
curl -s "$GW/api/v1/admin/audit/content?targetId=$POST_ID" -H "authorization: Bearer $ADMIN" | jq
```

Expected: the posts, `204` twice, one `post.hide` entry with the reason and one `post.edit` entry. `unhide` works the same way; `DELETE /api/v1/admin/posts/{id}` takes no reason and cannot be undone.

- `PUT /api/v1/admin/posts/{id}` replaces the title and content of anyone's post, also a hidden one, which stays hidden. The author stays the same, and the entry names what changed (`title`, `content`) but not the old text.
- A hidden post answers 404 to everyone, its author included, and leaves the lists, the search results and its comments' list until it is shown again. Admins still read it, and deleted posts too (`status=hidden`, `status=deleted`).
- `GET /api/v1/admin/comments` lists comments by `postId`, `authorId`, `status` (`visible`, `deleted`) and text, and `DELETE /api/v1/admin/comments/{id}` deletes one. Comments of a deleted post keep their own state, so they can still count as `visible` there. Authors delete their own with `DELETE /api/v1/posts/{postId}/comments/{commentId}`.
- `GET /api/v1/admin/files` lists files by `ownerId` and `status` (`pending`, `active`, `deleted`), also while file storage is off, and `DELETE /api/v1/admin/files/{id}` deletes the object, then the record (503 and no change when file storage is off or fails). Posts that show the file keep a broken image.
- Files shown in a hidden post stay reachable at their public URL: delete those files too.
- An upload URL works for up to 2 hours, also after the deletion: the sweep (3-5e) removes a file uploaded again within 3 and a half hours of its creation, and deleting it again removes it at once. Suspending the uploader stops new upload URLs only.
- board asks the revocation list, not the database: an admin whose role was revoked keeps board's admin API until the token expires (15 minutes). To stop that at once, have another admin suspend the member (above).
- A rollback to a release from before hiding shows hidden posts until the newer release is back.

### 3-5c. Terms and consent

Terms (`TOS`, `PRIVACY`, `MARKETING`) are rows in the user database, published by an admin (3-5b). There is no way to change or delete a version, and the database refuses to update a published row, so every consent keeps pointing at the text the member saw. To correct one, publish a new version.

```sh
curl -s -X POST $GW/api/v1/admin/terms -H "authorization: Bearer $ADMIN" -H "$JSON" \
  -d '{"kind":"TOS","version":"2026-12","title":"Terms of Service","content":"...","required":true}' | jq
curl -s "$GW/api/v1/admin/terms?kind=TOS" -H "authorization: Bearer $ADMIN" | jq
```

Expected: the version, in effect at once. With `"effectiveAt":"2027-01-01T00:00:00+09:00"` it takes effect then; until that time `GET /api/v1/terms/TOS/versions` already shows it, as advance notice, and `GET /api/v1/terms` does not. A version or an effective time the kind already has answers 409, a time in the past or from 2038 on 400. Rows inserted with SQL work too but leave no entry in the audit log.

The text of a version is meant to be Korean: readers get it marked `ko`. An admin can add an English translation, once per version; like the version, it cannot be changed, so a wrong one is corrected by publishing a new version:

```sh
TOS=$(curl -s "$GW/api/v1/admin/terms?kind=TOS" -H "authorization: Bearer $ADMIN" | jq -r '.items[0].id')
curl -s -X POST "$GW/api/v1/admin/terms/$TOS/translations" -H "authorization: Bearer $ADMIN" -H "$JSON" \
  -d '{"locale":"en","title":"Terms of Service","content":"..."}' | jq
curl -s "$GW/api/v1/terms?locale=en" | jq '.[] | {kind, locale, title}'
```

Expected: 201, then 409 for a second one. `?locale=en` works on `/terms`, `/terms/{kind}/versions` and `/users/me/consents`; a version without a translation comes in the original, and `locale` in the answer says which text it is. Sign-up and `POST /users/me/consents` take the `locale` the terms were shown in, and the history row (`terms_consents.locale`) keeps the language of the text the member saw; NULL means the original.

Once a required version is in effect, sign-up must list its id in `agreedTermsIds`, or user answers 400:

```sh
TERMS=$(curl -s $GW/api/v1/terms)                          # versions in effect, public
TOS=$(echo "$TERMS" | jq -r '.[] | select(.kind=="TOS") | .id')
curl -s -X POST $GW/api/v1/users -H "$JSON" \
  -d "{\"email\":\"carol@example.com\",\"password\":\"correct-horse-battery\",\"nickname\":\"carol\",\"agreedTermsIds\":[\"$TOS\"]}"
```

A signed-in member reads and answers consents; every answer is a new history row that is never changed (GDPR Art. 7(1): the service can show who agreed to which version, and when):

```sh
curl -s $GW/api/v1/users/me/consents -H "authorization: Bearer $TOKEN"          # state + pendingRequired
curl -s -X POST $GW/api/v1/users/me/consents -H "$JSON" -H "authorization: Bearer $TOKEN" \
  -d "{\"answers\":[{\"termsId\":\"$TOS\",\"agreed\":true}]}"
curl -s "$GW/api/v1/users/me/consents/history?page=0&size=20" -H "authorization: Bearer $TOKEN"
```

Expected: `pendingRequired` lists required versions the member has not agreed to, such as a new version or anything after an OAuth sign-up (OAuth sign-up collects no consent; the client asks after the first sign-in). Withdrawing an agreed required version answers 409: deleting the account is the way out. An answer equal to the current one adds no row. A request lists at most 16 terms ids.

### 3-5d. Withdrawal and the purge

`DELETE /api/v1/users/me` withdraws the member: sign-in, refresh and member lookups stop at once, every refresh token is revoked, and the admin role is dropped (a restore does not bring it back). The personal data stays for the retention (`retention.withdrawn_member_days`, 30 days), so the member can come back; then the purge deletes the member with its identities, consents, notifications and push subscriptions. Until then the email stays taken: a new sign-up with it answers 409. Withdrawing again with a token from before answers 404. A withdrawal, restore, recovery or password reset of the same member that arrives while another is running answers 409 (a recovery confirm has used one of the code's checks by then); retry it. When Redis does not answer, these calls answer 503.

```sh
curl -s -o /dev/null -w '%{http_code}\n' -X DELETE $GW/api/v1/users/me -H "authorization: Bearer $TOKEN"        # 204
curl -s -o /dev/null -w '%{http_code}\n' -X POST $GW/api/v1/users/me/restore -H "authorization: Bearer $TOKEN"  # 204
```

Restoring with the access token works only while the one issued before the withdrawal is valid (15 minutes). After that the member restores while signed out with a code mailed to the address (mail on, see below):

```sh
curl -s -o /dev/null -w '%{http_code}\n' -X POST $GW/api/v1/users/recovery/request \
  -H 'content-type: application/json' -d '{"email":"kim@example.com"}'                    # 202
curl -s -o /dev/null -w '%{http_code}\n' -X POST $GW/api/v1/users/recovery/confirm \
  -H 'content-type: application/json' -d '{"email":"kim@example.com","code":"<code>"}'  # 204
```

The request answers 202 for any well-formed email and mails only a member withdrawn within the retention, so the answer does not tell whether the account exists (a malformed email answers 400; past 16 requests in flight, more are dropped with a warning in the log). The code has 8 letters, lives 10 minutes and allows 5 checks; a new code for the same email is issued at most once a minute and does not grant new checks (`recovery.*`). Every failure answers the same 400. Once the checks are used up, no new code is mailed until the count expires (at most 10 minutes later). COMPROMISE: someone who knows a withdrawn member's email can keep that member's recovery locked this way, as with the sign-in lock. Redis keeps only hashes of the email and the code. Both ways of restoring end the member's sessions again, so the member signs in afresh. An OAuth member keeps the provider link until the purge, so signing in with that provider answers 401 meanwhile.

Mail: `APP__MAIL__ENABLED=true` turns it on and `APP__MAIL__PROVIDER` picks how it is sent. `APP__MAIL__FROM` is the sender, an address or `Name <address>`; quote the second form (`APP__MAIL__FROM='Blueprint <noreply@mail.example.com>'`), because the deploy scripts read the file as shell. Mail on with a setting of the provider missing stops user at startup.

| Provider | Settings | Limits |
| --- | --- | --- |
| `resend` (default), HTTPS API | `RESEND_API_KEY` (a key with sending access only) and `APP__MAIL__FROM` on a domain verified in Resend | Free plan: 100 mails a day, 3,000 a month |
| `gmail`, SMTP on port 587 with STARTTLS | `GMAIL_SMTP_EMAIL` and `GMAIL_APP_PASSWORD` (Google Account > Security > App passwords, needs 2-Step Verification; write the 16 letters without the spaces Google shows). The sender falls back to the account | About 500 mails a day per account |

- **A deployment that already sends through Gmail must set `APP__MAIL__PROVIDER=gmail`**, or user refuses to start without `RESEND_API_KEY`.
- Resend domain: use a subdomain such as `mail.example.com`, so the reputation of this mail stays apart from the main domain's. Add the DKIM, SPF and DMARC records Resend shows on that subdomain only.
- COMPROMISE: the Resend quota is shared by all mail. One registered email asked for a code every minute uses up a free day in about 100 minutes; until 00:00 UTC no code or notice goes out, while the API still answers 202. user logs the error `mail quota exceeded` with `quota=daily` or `quota=monthly`: alert on it. Then wait for the reset, move to a paid plan, or switch to `gmail` for the time being.
- Off, user logs `mail is off; not sent` with the subject only, so a recovery or a password reset cannot be finished locally without a mail account.

A comment also mails the post author once (`APP__NOTIFICATION__POST_URL_BASE` is the web origin of the links in mail; user warns at startup if it is still localhost outside the local profile); a failed send is logged, not retried.

The purge is one use case with two entry points, both idempotent and working in batches of 500:

| Where | How it runs |
|---|---|
| Kubernetes | CronJob `user-purge-withdrawn` (Helm `services.user.jobs.purge-withdrawn`, 03:30 UTC) runs the user image as `server purge-withdrawn` and exits |
| Any machine with the database | `eval "$(scripts/gen-jwt-keys.sh)" && cargo run -p user-app -- purge-withdrawn` (same settings as the service, JWT key included). Local and Compose runs purge only this way |
| fly.io, or any scheduler outside the cluster | `POST /internal/v1/users/purge-withdrawn` with `authorization: Bearer $APP__ADMIN__JOB_TOKEN` answers `{"purged": n}`. Off while the token is empty; the edge never routes `internal` paths |

On fly.io there is no CronJob. COMPROMISE: `.github/workflows/purge-withdrawn.yml` runs daily on GitHub, opens `fly proxy` to `<prefix>-user.flycast` and calls the internal API. It reads `FLY_API_TOKEN`, `FLY_APP_PREFIX` and `APP__ADMIN__JOB_TOKEN` from the repository secret `ENV_PROD` (the whole `.env.prod`, see [deploy-fly.md](deploy-fly.md)); without that secret the run is skipped, and with it but without the tokens the run fails, so a missed purge shows as a failed workflow. GitHub may start a scheduled run late and turns schedules off in a repository with no activity for 60 days; a late run only deletes later.

### 3-5e. File uploads

board signs an upload; the client sends the bytes straight to the store, then asks board to check them. The bytes never pass through board or the edge. Off by default: the file endpoints answer 503.

1. Pick a store and set the keys in `.env`, `.env.k8s` or `.env.prod`:

   | Store | Keys |
   |---|---|
   | Supabase Storage | `APP__STORAGE__PROVIDER=supabase`, `APP__STORAGE__SUPABASE__URL=https://<ref>.supabase.co`, `APP__STORAGE__SUPABASE__SECRET_KEY` (Project Settings > API Keys > Legacy: the `service_role` key; Storage refuses `sb_secret_` keys from a server) |
   | AWS S3 | `APP__STORAGE__PROVIDER=s3`, `APP__STORAGE__S3__REGION`, and `APP__STORAGE__S3__ACCESS_KEY_ID` with `APP__STORAGE__S3__SECRET_ACCESS_KEY` (both empty: `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` from the environment; instance and pod roles are not read) |
   | S3-compatible (MinIO, Supabase's S3 endpoint) | as AWS S3, plus `APP__STORAGE__S3__ENDPOINT` (path-style URLs). For Supabase's S3 endpoint also set `APP__STORAGE__PUBLIC_BASE_URL=https://<ref>.supabase.co/storage/v1/object/public/<bucket>` |

   Then `APP__STORAGE__BUCKET=<bucket>` and `APP__STORAGE__ENABLED=true`. On Supabase, also limit the bucket (Storage > bucket > Edit) to the allowed MIME types below and 10 MB, so the store refuses anything else at upload: a Supabase signed URL binds only the path. The bucket must be public: files are served from `APP__STORAGE__PUBLIC_BASE_URL` (a CDN), or by default from the store's public address. For a browser upload to S3, the bucket's CORS rules must allow `PUT` from the web origin with the headers `Content-Type`, `Content-Disposition` and `If-None-Match`. Storage on with a needed key empty, a publishable Supabase key, a Supabase URL, S3 endpoint or public base URL that is not https (except this machine), or temporary AWS credentials (`AWS_SESSION_TOKEN`, never refreshed here) stops board at startup with the reason. The keys stay on the server; the client only sees signed URLs.

   On fly, apply the keys with `scripts/fly/deploy.sh board`. board runs with the Alloy sidecar in a multi-container machine, where a secret reaches the app container only if the machine config names it; `fly secrets set` alone stores the value but the app never sees it, and the file endpoints keep answering 503 "file storage is off".

2. The flow (a token is required; PNG, JPEG, GIF, WebP and PDF, up to 10 MB):

   ```sh
   # 201 {"fileId","uploadUrl","method":"PUT","headers":{"Content-Type":"image/png",...},"expiresIn","url"}
   curl -s -X POST localhost:8080/api/v1/files/presign -H "Authorization: Bearer $AT" \
     -H 'Content-Type: application/json' -d '{"fileName":"a.png","contentType":"image/png","size":1234}'
   # Send every header from "headers"; on S3 they are signed, and If-None-Match: * stops a second upload.
   curl -X PUT -H 'Content-Type: image/png' -H 'Content-Disposition: inline' -H 'If-None-Match: *' \
     --data-binary @a.png "$UPLOAD_URL"
   # 200 {"fileId","fileName","mimeType","size","url"}
   curl -s -X POST localhost:8080/api/v1/files/presign/$FILE_ID/callback -H "Authorization: Bearer $AT"
   curl -s -X DELETE localhost:8080/api/v1/files/$FILE_ID -H "Authorization: Bearer $AT"   # 204
   ```

   The callback reads the size, the stored Content-Type and the first bytes of the object. An object over 10 MB (413), of another size than signed (400), or whose stored type or content is not the signed type (415) is removed. A missing file, an object not uploaded yet, or someone else's file answers 404 on the callback and on delete. All three calls first check that the caller has not withdrawn, as writing a post does: `403` for a withdrawn member, `503` when board cannot reach Redis. The signed URL expires after `expiresIn` seconds: 5 minutes on S3, 2 hours on Supabase.

   While storage is on, board removes every 30 minutes the pending files (records and objects) that were not confirmed within 3 hours, and those deleted within 3 hours of their creation, so an upload to the URL of a deleted file goes too. A record goes only after its object, so a failed object delete is retried. The recorded store is informational: switching `APP__STORAGE__PROVIDER` does not move existing files. This is a compromise of the public bucket: an uploaded object can be fetched by its URL before the callback checks it, until that sweep. A production setup uploads to a private bucket or prefix and copies the object to the public one after the check.

#### Profile photos

`GET /api/v1/users/me` answers `avatar: {"url","source"}`, or null: the photo the member uploaded, or else the photo link of the provider linked last (Google `picture`, GitHub `avatar_url`; only links to the providers' own image hosts are kept). A link is refreshed at each sign-in with that provider and goes when it is unlinked.

`PUT /api/v1/users/me/avatar` takes the image itself (WebP or JPEG, square, at most 512 pixels a side and 512 KB); `DELETE` on the same path removes it. These bytes do pass through the edge and user: they are small, and user keeps only what a decoder needs before it stores them, without EXIF (location), XMP, comments and thumbnails. A member has one object, `avatars/<random id>`, which a new photo replaces; the `v` in the address changes, and the object is stored with `Cache-Control: max-age=3600`.

user has a store of its own, set with the same `APP__STORAGE__*` keys (a public bucket that allows `image/webp` and `image/jpeg` up to 512 KB). In `.env.prod` they are named `USER_STORAGE__*`, and the deploy scripts pass them to user as `APP__STORAGE__*`; on the Oracle nodes add `APP__STORAGE__*` to `user-secrets` ([deploy-micro.md](deploy-micro.md#new-settings-and-secrets)). While it is off, uploads answer 503 and provider photos still show.

The row of an upload (`user_avatars`) is written before its file and deleted after it, so a file can always be found again, except one whose upload timed out and finished only after the member deleted the photo. A purge deletes the member first, then the files of purged members. A file that cannot be deleted keeps its row, is logged as `photos of purged members not deleted`, and is tried again by the next purge.

### 3-5f. Web push

The browser subscribes with the Push API and sends the subscription's JSON (`PushSubscription.toJSON()`) to user. The member's token is needed for every call:

```bash
curl -s -o /dev/null -w '%{http_code}\n' -X POST $GW/api/v1/users/me/push-subscriptions \
  -H "authorization: Bearer $TOKEN" -H 'content-type: application/json' \
  -d '{"endpoint":"https://fcm.googleapis.com/fcm/send/<id>","keys":{"p256dh":"<65 bytes, base64url>","auth":"<16 bytes, base64url>"}}'  # 201
curl -s -o /dev/null -w '%{http_code}\n' -X DELETE -G $GW/api/v1/users/me/push-subscriptions \
  -H "authorization: Bearer $TOKEN" --data-urlencode 'endpoint=https://fcm.googleapis.com/fcm/send/<id>'  # 204
```

user sends only to `https` endpoints of the known push services (FCM, Mozilla, Windows, Apple; `PUSH_SERVICE_HOSTS` in `services/user/application/src/push.rs`), so a client cannot make the server call another address. An endpoint on another host or port, with credentials or whitespace, or over 500 characters, and keys of the wrong size answer 400; a withdrawn member answers 404. Subscribing an endpoint again moves it to the caller with the new keys (COMPROMISE: browsers shared between accounts; whoever learns an endpoint URL can take it over). A member keeps the latest 20 subscriptions; older ones are deleted. Unsubscribing an unknown endpoint still answers 204. A comment pushes `댓글이 달렸어요` to the post author's latest 10 subscriptions at once (payload `{"title","body","url"}`, `url` the post's path `/posts/{id}` on the web origin, which the web app's service worker opens on click), next to the mail and independent of it; a withdrawn member gets no push. There is no test-send endpoint: to see a push arrive, comment on the member's post from another account (step 5 of 3-5), or run the unit tests. A push service answering 404 or 410 means the subscription is gone, so user deactivates it; any other failure (a wrong VAPID key answers 403) is logged and the subscription kept.

To send, set `APP__PUSH__ENABLED=true` with a VAPID key pair (RFC 8292) in `VAPID_PUBLIC_KEY` and `VAPID_PRIVATE_KEY`, and optionally a contact in `APP__PUSH__SUBJECT` (`mailto:` or `https:`). `npx web-push generate-vapid-keys` prints a pair in the expected form; the web app subscribes with the same public key. Push on with a key missing, keys that do not form a pair, or a subject that is not a `mailto:` address or an `https://` URL stops user at startup. Off, user logs `web push is off` instead of sending.

### 3-5g. Author nicknames and photos (copy of user's data)

Posts and comments carry `authorNickname` and `authorAvatarUrl`, the author's current nickname and the address of the photo shown (null without one). board does not call user for it: user records every member change (sign-up, nickname change, another photo shown, withdrawal, restore, purge) as a `user.member.changed` event in its outbox, in the same transaction as the change, and board keeps a copy of each member's public profile in its own table `member_profiles` (Event-Carried State Transfer: the event carries the data, so board never asks user). The copy is a local replica of user's data that only board's query side reads: it joins them into the post and comment views. Each event carries the whole snapshot and a version (`users.profile_version`) that grows by one per change; board keeps a snapshot only if its version is higher than the stored one, so redelivered or reordered events change nothing.

```sh
curl -s -X PATCH $GW/api/v1/users/me -H "authorization: Bearer $TOKEN" \
  -H 'content-type: application/json' -d '{"nickname":"lee"}'     # 200, the member with the new nickname
curl -s $GW/api/v1/posts | jq '.items[0].authorNickname'            # "lee", a moment later
```

- **Eventual consistency**: the new nickname shows once the relay (every `events.relay_interval_ms`) and board's consumer have passed it on, normally within a few seconds. If board is stopped (fly.io stops it when idle), the events wait in its queue and apply when it starts.
- Both are `null` when the author withdrew (until a restore), was purged, or is not in the copy yet. The front end then shows a placeholder.
- The access token keeps the old `nickname` claim until the next refresh.
- **Filling a new copy**: board's table starts empty, so authors who signed up before it existed have no nickname, and those whose last event is older than the photo field have no photo. Run once, after every user and board instance runs the new release (an older board drops the photo of an event it handles), against user's database: `eval "$(scripts/gen-jwt-keys.sh)" && cargo run -p user-app -- republish-members` (on Kubernetes or fly.io, run the user image with the argument `republish-members`). It records every member's snapshot again and the relay publishes them; running it twice is harmless. A member purged while an older board still ran can keep the address in the copy: `UPDATE member_profiles SET avatar_url = NULL WHERE status = 'deleted'` on board's database clears it.
- Only the nickname and the photo's address cross the service boundary: email and other personal data stay in user. After a purge, earlier events with them remain in user's outbox until `events.outbox_retention_days` and in a dead-letter queue until someone empties it. If board dead-letters a member's `deleted` event, replay it from `user.events.dlq` (RabbitMQ management UI, "Move messages"); `republish-members` cannot resend it because the member is gone.
- A nickname is 1 to 50 characters, without control characters or invisible ones (zero-width, bidirectional controls, fillers, variation selectors), so it cannot disguise itself as another name. An OAuth member gets the provider's name, or `member` when that name is unusable; the email is never used, since the nickname is public.

### 3-5h. Post search (search engine index)

`GET /api/v1/posts/search?q=<words>&page&size&from&to` finds posts by title and content, best match first; `from` and `to` are days in UTC, both included. Matching runs in an OpenSearch index instead of `LIKE` queries on board's database: a projection in a separate store that decides which posts match and in what order, while the posts shown are read from the database. The database stays the source of truth, and the index follows it:

1. Every post change (create, edit, delete) writes a `board.post.changed` event (`postId`) to board's outbox in the same transaction.
2. The indexer, a consumer inside board with its own group (`board-search`) on `board.events`, reads the post's current state from the database and overwrites its document (title and searchable text), or removes it once the post is deleted. Events carry ids only (event notification, unlike the author copy in 3-5g, whose events carry the data), so a redelivered event writes the current state.
3. The engine returns the ids of the best matches; board then reads those posts, with the author's current nickname, from its database, as the list does. A post deleted since it was indexed is left out (the indexer removes its document; a search changes nothing), so a stale document never shows a deleted post or an old nickname.
4. Searches read the alias `posts`; the indexer writes to `posts-write`. Both start on the index `posts-1`.

```sh
docker compose -f deploy/compose/dev.yml --profile search up -d --wait opensearch   # OpenSearch with nori, about 1 GB of memory
# board, with these in .env (or exported):
#   APP__SEARCH__ENABLED=true  APP__SEARCH__URL=http://localhost:9200  APP__SEARCH__ANALYZER=nori
curl -s "$GW/api/v1/posts/search?q=고양이" | jq '.totalElements, .items[0].title'
```

- **Eventual consistency**: a new or edited post is found by its new words once the relay, the indexer and the engine's refresh (1 second) have passed, normally within a few seconds. Compromise: with several board instances, two changes to the same post handled at once can leave the older text indexed until the next change or a rebuild; the post shown is still the current one. A page can hold fewer items than `size` when stale documents were dropped, and `totalElements` counts matches up to 10,000.
- **Off or down**: with `APP__SEARCH__ENABLED=false` (the default) or when the engine does not answer, search answers `503` and the rest of the board works. The indexer retries a failed event and then moves it to `board.events.dlq`; that queue also holds user's dead letters, and "Move messages" back to the `board.events` exchange reaches both groups, so after a long outage rebuild the index instead. The edge limits search to 60 requests a minute per client (`services.board.routes.search.perMinute` on Kubernetes), does not retry a `503`, and pages stop at the 1,000th result.
- **Circuit breaker**: without it, every search waits the whole `APP__SEARCH__TIMEOUT_MS` (3 seconds) while the engine does not answer (measured: 3.0 s per request, 20 at once alike). The search calls of requests go through a count-based breaker (`blueprint_core::breaker`, resilience4j's model, `search.breaker` in `config/default.yaml`, `APP__SEARCH__BREAKER__*`): when half of the last 20 calls failed, once 10 are in, it opens and searches answer `503` with `Retry-After` at once, without calling the engine, for 30 seconds; then 3 calls go through and decide whether it closes or opens again. Timeouts, connection errors, `5xx` and `429` count as failures; other `4xx` do not. There is no retry in the service (the edge does not retry a `503` either), so an outage does not multiply the calls. The indexer and the rebuild bypass the breaker: they have their own retries. The state is the gauge `resilience4j_circuitbreaker_state{name="search",state}` (1 for the current state) and refused calls `resilience4j_circuitbreaker_not_permitted_calls_total{name="search",kind="not_permitted"}`, and the calls let through are timed in `resilience4j_circuitbreaker_calls_seconds{name="search",kind}` (`successful`, `failed`, or `ignored` for a `4xx`; the Kotlin services release a `4xx` without timing it, so their `ignored` stays 0) on `/metrics`, the names the Kotlin services export; each change of state is logged. Each instance keeps its own breaker. Only search has one: the other synchronous calls on the request path (object storage, the mail of a local sign-in link, the OAuth providers) are too rare to fill the window before an outage ends. They have their own caps instead: object storage gives up after 10 seconds (3 to connect), and every database connection caps one statement at `APP__DATABASE__STATEMENT_TIMEOUT_MS` (10 seconds; PostgreSQL `statement_timeout`, MySQL `max_execution_time` for `SELECT`; `0` turns it off).
- **Rebuilding the index**: `cargo run -p board-app --bin board -- reindex-search` (on Kubernetes or fly.io, run the board image with the argument `reindex-search`). It creates `posts-<time>`, moves `posts-write` there, copies every post from the database (a document the indexer wrote meanwhile is kept; a post deleted while its batch was copied is removed again), moves `posts` there and deletes the older `posts-<number>` indexes no alias points at. If it fails, writes go back to the current index, and changes made while it ran are not searchable until it runs again: run it again. Run one at a time. Run it after changing the analyzer or the mapping, after the engine lost data or was powered off (Aiven's free plan powers a service off when it sees no activity for a while), or when posts existed before search was turned on. Searches keep working during the rebuild, but match the old index until it ends.
- **Analyzer** (`APP__SEARCH__ANALYZER`): `nori` splits Korean into morphemes (the `analysis-nori` plugin; the compose image installs it, Amazon OpenSearch Service includes it). `icu` splits on word boundaries (the `analysis-icu` plugin) for hosts without nori, such as Aiven's free plan; a compromise: particles stay attached, so `고양이를` does not match `고양이`. `standard` needs no plugin and matches overlapping two-character pieces of Korean text. Changing it needs a rebuild.
- **Hosting**: any OpenSearch 2 or 3, or Elasticsearch 7.10 or later, reached with `https://user:password@host:port`. Amazon OpenSearch Service works with fine-grained access control (a master user, basic auth); IAM request signing would be another adapter behind the same port (`SearchIndex`).

### 3-5i. Two-step sign-in (TOTP)

A member can add a second factor: a 6-digit code from an authenticator app (Google Authenticator, Microsoft Authenticator, 1Password and others) that changes every 30 seconds (TOTP, RFC 6238[^totp]). Off by default; then `/api/v1/auth/mfa/*` returns 404 and nobody is asked for a code.

```sh
# user, with these in .env (or exported):
#   APP__AUTH__MFA__ENABLED=true  APP__AUTH__MFA__ENCRYPTION_KEY=$(openssl rand -base64 32)

# 1) Start the setup: a new secret, shown once (otpauthUri goes into a QR code)
curl -s -X POST $GW/api/v1/auth/mfa/totp/setup -H "Authorization: Bearer $TOKEN" | jq
# {"secret":"JBSW...","otpauthUri":"otpauth://totp/Blueprint:kim%40example.com?secret=...","expiresIn":600}

# 2) Scan it (or type the secret), then confirm with the first code: TOTP is on,
#    and the 10 recovery codes come back once (keep them somewhere safe)
curl -s -X POST $GW/api/v1/auth/mfa/totp/activate \
  -H "Authorization: Bearer $TOKEN" -H "$JSON" -d '{"code":"123456"}' | jq
# {"recoveryCodes":["7K3M-Q9TZ-...","..."]}

# 3) Sign in again: 403 with an mfaToken instead of tokens (the same for Google and GitHub)
MFA=$(curl -s -X POST $GW/api/v1/auth/signin -H "$JSON" \
  -d '{"email":"kim@example.com","password":"long-enough-passphrase"}' | jq -r .mfaToken)
curl -s -X POST $GW/api/v1/auth/mfa/verify -H "$JSON" \
  -d "{\"mfaToken\":\"$MFA\",\"code\":\"123456\"}" | jq .accessToken

# 4) Sensitive changes need a fresh code in a header: unlinking a provider, turning TOTP off,
#    new recovery codes (the old ones stop working)
curl -s -X POST $GW/api/v1/auth/mfa/recovery-codes \
  -H "Authorization: Bearer $TOKEN" -H "X-MFA-Code: 123456" | jq
curl -s -o /dev/null -w '%{http_code}\n' -X DELETE $GW/api/v1/auth/mfa/totp \
  -H "Authorization: Bearer $TOKEN" -H "X-MFA-Code: 123456"

# 5) Lost phone: a recovery code goes wherever a code goes (verify, X-MFA-Code), once each
curl -s -X POST $GW/api/v1/auth/mfa/verify -H "$JSON" \
  -d "{\"mfaToken\":\"$MFA\",\"code\":\"7K3M-Q9TZ-...\"}" | jq .accessToken
```

How it works, and the choices behind it:

- **Secret**: 20 random bytes from the operating system's CSPRNG (RFC 4226 asks for at least 128 bits and recommends 160[^hotp]), HMAC-SHA-1, 6 digits, 30-second steps: the parameters every app supports. The setup secret waits 10 minutes in Redis (`auth.mfa.enroll_secs`) and becomes active only after a right code, so a secret the member never scanned cannot lock them out.
- **Storage**: columns on `users` (`migrations/user/*/V9__totp_secret.sql`, `V10__totp_state_and_recovery_codes.sql`): `totp_secret_enc`, `totp_key_version`, `totp_enabled_at` (when it was turned on; NULL means off) and `totp_last_used_step`. They stay on `users` because they are one-to-one with the member and read with it at every sign-in. `totp_secret_enc` is `Base64(nonce 12 bytes || ciphertext 20 || tag 16)`, 64 characters, sealed with AES-256-GCM[^gcm] with a fresh random nonce per seal and the member id as additional data, so a value copied to another row does not open. The server needs the secret itself to compute codes, so it can be encrypted but not hashed (RFC 4226 section 7.5 recommends encrypting stored secrets[^hotp]). The keys live only in the environment; a database dump alone reveals no secret.
- **Checking a code**: the steps just before and after the current one are accepted for clock drift (RFC 6238 section 5.2), and the comparison runs in constant time. An accepted step is written to `totp_last_used_step` with one conditional `UPDATE` (only if it is later than the stored step), so a code works once even with several user instances, and a code of an earlier step is refused too (RFC 6238 section 5.2: a verifier must not accept the second attempt of the same code[^totp]; NIST SP 800-63B[^nist]). One consequence: after a code is used, the next one is accepted from the following 30-second step. Every attempt is counted before the check, per member, with the sign-in limits (`auth.sign_in`: 5 in 15 minutes, then 429 with `Retry-After`); NIST SP 800-63B requires such a limit[^nist]. The edge also limits `/api/v1/auth` per client address.
- **Recovery codes**: turning TOTP on returns 10 single-use codes once (OWASP[^owasp]); `POST /api/v1/auth/mfa/recovery-codes` replaces them (with a fresh code). Each is 24 Crockford Base32 symbols (120 random bits) shown as `XXXX-XXXX-XXXX-XXXX-XXXX-XXXX`; case, spaces and hyphens do not matter. Table `mfa_recovery_codes` keeps only the SHA-256 of each code and `used_at`: a secret of 112 bits or more may be stored with a plain approved hash, while a shorter one would need a salted password hash (NIST SP 800-63B, look-up secrets[^nist]). `GET /api/v1/auth/identities` returns `recoveryCodesLeft`. Turning TOTP off deletes them.
- **Sign-in**: when the password (or the provider) is right and the member has TOTP on, the answer is 403 `application/problem+json` with `mfaToken` (32 random bytes; Redis keeps only its SHA-256, 5 minutes, `auth.mfa.challenge_secs`) instead of tokens. `POST /api/v1/auth/mfa/verify` trades it with a right code for the usual token pair; the token works once. A `linkToken` sent with the password is applied only after the code, so a password alone links nothing.
- **Step-up**: changing the password, adding an email and password sign-in, unlinking a provider, turning TOTP off and new recovery codes ask a member with TOTP on for a fresh code (or a recovery code) in `X-MFA-Code` (OWASP: ask for the second factor again before sensitive changes[^owasp]). A header and not a body, because content in a DELETE request has no defined meaning (RFC 9110 section 9.3.5). Members without TOTP are not asked; the client shows a confirmation instead. Changing the nickname is not guarded (low risk).
- **Status**: `GET /api/v1/auth/identities` also returns `totpAvailable` (the server offers TOTP), `totpEnabled` (this member has it on), `recoveryCodesLeft` and `adminTotpRequired` (an admin whose tokens wait for TOTP, 3-5b).
- **Keys**: `APP__AUTH__MFA__ENCRYPTION_KEY` (32 bytes in Base64) is the current key and `APP__AUTH__MFA__KEY_VERSION` (default 1) its version, written to `totp_key_version` with every secret it seals. `APP__AUTH__MFA__PREVIOUS_KEYS` lists retired keys as `<version>:<key>`, comma-separated, that still open older secrets. Each secret opens with the key of its recorded version. Enabled without a current key, or with a malformed version, a key of another length or a repeated version, user stops at startup.
- **Rotating the key**: NIST SP 800-57 Part 1 asks for a limited cryptoperiod per key; a retired key may still decrypt during the transition, and then should be destroyed once nothing depends on it[^keymgmt]. Rotate on a schedule (for example yearly) and at once if a key may have leaked:

  ```sh
  # 1) In .env (or .env.k8s / .env.prod), keep the old key readable and add a new current one
  APP__AUTH__MFA__PREVIOUS_KEYS=1:<old key>        # add to any older entries
  APP__AUTH__MFA__ENCRYPTION_KEY=$(openssl rand -base64 32)
  APP__AUTH__MFA__KEY_VERSION=2                    # higher than every version in use
  # 2) Deploy user. New secrets are sealed with version 2; old ones still open.
  # 3) Seal every older secret again with the current key (safe to run again)
  # (on Kubernetes or fly.io, run the user image with the argument reencrypt-totp and the same env)
  eval "$(scripts/gen-jwt-keys.sh)" && cargo run -p user-app -- reencrypt-totp
  # 4) When it logs failed=0, clear PREVIOUS_KEYS and deploy again: the old key is no longer needed
  APP__AUTH__MFA__PREVIOUS_KEYS=
  ```

  `reencrypt-totp` reads members whose `totp_key_version` differs from the current one in batches of 100 and writes each new value only if the row still holds the old one. It ends with an error, naming no secret, when a secret's version has no configured key. A key that is lost cannot be recovered: those members turn TOTP on again (see "Lost phone").
- **Lost phone**: a recovery code signs in once, and with it the member can turn TOTP off or get new codes. Without codes, an operator turns TOTP off for the member after checking who they are: `UPDATE users SET totp_secret_enc = NULL, totp_key_version = NULL, totp_enabled_at = NULL, totp_last_used_step = NULL WHERE id = '<member id>'; DELETE FROM mfa_recovery_codes WHERE user_id = '<member id>';`. Account recovery (3-5d) and a password reset (3-5j) by mail do not turn TOTP off, so mail alone never bypasses the second factor.
- Turning TOTP on or off does not end the member's other sessions. Turning the feature off (`APP__AUTH__MFA__ENABLED=false`) stops asking everyone for codes; the stored secrets stay and apply again when it is turned back on.

[^totp]: RFC 6238, TOTP: Time-Based One-Time Password Algorithm. https://www.rfc-editor.org/rfc/rfc6238
[^hotp]: RFC 4226, HOTP: An HMAC-Based One-Time Password Algorithm, section 4 (shared secret length), section 7.5 (managing shared secrets) and appendix D (test values). https://www.rfc-editor.org/rfc/rfc4226
[^gcm]: NIST SP 800-38D, Recommendation for Block Cipher Modes of Operation: Galois/Counter Mode (96-bit nonces, never reused under one key). https://csrc.nist.gov/pubs/sp/800/38/d/final
[^nist]: NIST SP 800-63B, Digital Identity Guidelines: Authentication and Lifecycle Management, OTP verifiers (one acceptance per code, approved cryptography), look-up secrets (section 3.1.2: single use, a plain approved hash from 112 bits) and rate limiting. https://pages.nist.gov/800-63-4/sp800-63b.html
[^owasp]: OWASP Multifactor Authentication Cheat Sheet. https://cheatsheetseries.owasp.org/cheatsheets/Multifactor_Authentication_Cheat_Sheet.html
[^keymgmt]: NIST SP 800-57 Part 1 Rev. 5, Recommendation for Key Management: General, section 5.3 (cryptoperiods) and section 7 (key states: a deactivated key may still process protected data; destroy it when no longer needed). https://csrc.nist.gov/pubs/sp/800/57/pt1/r5/final

### 3-5j. Password reset by mail

A member who forgot the password resets it while signed out with a code mailed to the address (mail on, see 3-5d):

```sh
curl -s -o /dev/null -w '%{http_code}\n' -X POST $GW/api/v1/users/password-reset/request \
  -H 'content-type: application/json' -d '{"email":"kim@example.com"}'    # 202
curl -s -o /dev/null -w '%{http_code}\n' -X POST $GW/api/v1/users/password-reset/confirm \
  -H 'content-type: application/json' \
  -d '{"email":"kim@example.com","code":"<code>","newPassword":"another-long-passphrase"}'    # 204
```

- **Request**: 202 for any well-formed email; only an active member with a password gets a mail. A member who signs in with a provider only has no password to reset.
- **Code**: the same rules as the recovery code (3-5d, `recovery.*`), under its own Redis keys (`pwreset:`), so neither code works for the other. COMPROMISE: someone who knows an email can ask for a code and spend its checks, which keeps new codes back for at most 10 minutes; signing in with the current password still works.
- **Confirm**: 204 stores the password, ends every session, lifts the sign-in lock of the email and mails a notice. A wrong email or code always answers the same 400; a password outside the policy answers 400 without using a check. 409 means that another change to the account was running or had just finished: ask for a new code if the old one no longer works. 503 means that Redis did not answer and the password did not change.
- **Unverified email**: the code proves that the member owns the address, so the email becomes verified. If it was not verified before, every linked provider is removed, since whoever signed up with the address first may have linked their own. The log line `password reset by mail code` has the count in `identities_removed`. The member links providers again from the profile.
- **Hold**: an access token issued before the reset works until it expires. For that time plus 120 seconds (17 minutes by default, Redis key `auth:reset-hold:<member id>`), linking a provider and turning TOTP on answer 423 with `Retry-After`. Signing in is not affected.
- **TOTP stays on**, so mail alone never bypasses the second factor. If someone else turned it on before the owner's reset, the owner still cannot sign in. After checking who the owner is, an operator turns TOTP off with the SQL under "Lost phone" (3-5i) and runs `DELETE FROM user_identities WHERE user_id = '<member id>' AND provider <> 'local';`. The owner then resets the password once more at once, which ends the sessions left over, and the operator checks that neither came back in between.

### 3-5k. Email verification

An email and password sign-up mails a link to the address (mail on, see 3-5d). The web page it opens reads the token from the link and confirms it as the signed-in member:

```sh
curl -s -o /dev/null -w '%{http_code}\n' -X POST $GW/api/v1/users/me/email-verification/confirm \
  -H "Authorization: Bearer $TOKEN" -H "$JSON" -d '{"token":"<token>"}'    # 204
curl -s -o /dev/null -w '%{http_code}\n' -X POST $GW/api/v1/users/me/email-verification \
  -H "Authorization: Bearer $TOKEN"    # 202: mails a new link; 429 within a minute of the last one
```

- **Why the member must be signed in**: a verified email lets a provider account with the same email link itself (3-5a). If the link alone were enough, the owner of an address could verify an account that someone else registered with it. Signed in, only someone who can sign in to the account can confirm. The owner of the address takes such an account over with a password reset (3-5j).
- **Link**: `<APP__NOTIFICATION__POST_URL_BASE>/verify-email#token=<token>`. The token is in the fragment, so it reaches no server log. It lives 24 hours and Redis keeps only its hash (`emailverify:token:<hash>`).
- **Confirm**: 204 marks the email verified, also when it already was. An unknown or expired token, or one mailed to another member, answers the same 400. 503 means that Redis did not answer; the same link still works.
- **Limits**: one mail a minute and five a day per member, and `APP__MAIL__VERIFICATION_DAILY_LIMIT` (50) a day for all members together, counted per UTC day. Over a limit, asking again answers 429 with `Retry-After`. COMPROMISE: many sign-ups can use up the shared limit, so a sign-up after that gets no mail and its member asks for a link the next day; password resets keep the rest of the mail quota, and an unverified member can use everything else.
- A sign-up answers 201 whatever happens to its mail: a failed or refused mail is logged with the member id. Provider sign-ups get none, since the provider verified the email.
- `scripts/e2e/smoke.sh` signs up too. Against an environment with mail on, set `SMOKE_EMAIL` to a mailbox that takes plus addresses (`name+tag@domain`), also as the repository secret for the workflows `fly` and `micro`. Without it the test runs only against a local edge (`localhost`, `127.0.0.1`, `*.local`) and refuses any other, since its `example.com` address accepts no mail.

### 3-5l. Feature flags

A feature flag switches a piece of behavior on or off per request without a restart, and can target callers (admins only, a share of members). Code asks for a flag through the [OpenFeature](https://openfeature.dev/) API with a default (`blueprint_core::flags`); the provider behind it decides. Ordinary settings stay in the config files and `APP__*` variables: they apply to every caller and change with a restart.

| `APP__FLAGS__PROVIDER` | Flags come from |
|---|---|
| `none` (default) | nowhere: every flag has its code default |
| `file` | the flagd flag file `APP__FLAGS__FILE` ([schema](https://flagd.dev/schema/v0/flags.json)), read again every `APP__FLAGS__POLL_INTERVAL_MS` (5000) |

The local profile reads `flags.json` at the repository root. On Kubernetes the chart renders `flags` from its values into the ConfigMap `blueprint-flags` and mounts it as a directory into services with `flags: true`. An unreadable or invalid file (including a flag whose `defaultVariant` is none of its variants, or whose rule does not compile) keeps the last good flags; a missing flag, a disabled one (`"state": "DISABLED"`) or one of the wrong type gets its code default.

| Flag | Default in code | What |
|---|---|---|
| `board-search` | on | `GET /api/v1/posts/search`. Off answers `503` with `search is switched off`; indexing goes on. `APP__SEARCH__ENABLED` still decides whether search exists at all (`search is off`) |

Each request is evaluated with the caller's user id as the targeting key and `role` from the token (`admin`, or absent). The sample flag keeps search for admins when its `defaultVariant` is `"off"`:

```sh
# local: edit flags.json, then within the poll interval
jq '.flags["board-search"].defaultVariant = "off"' flags.json > /tmp/f && mv /tmp/f flags.json
curl -s "$GW/api/v1/posts/search?q=cat" | jq .detail                     # "search is switched off"
curl -s "$GW/api/v1/posts/search?q=cat" -H "Authorization: Bearer $ADMIN" | jq .totalElements
# Kubernetes: patch the ConfigMap; the kubelet updates the mounted file (up to about a minute), no restart
kubectl -n blueprint get configmap blueprint-flags -o jsonpath='{.data.flags\.json}' \
  | jq '.flags["board-search"].defaultVariant = "off"' > /tmp/flags.json
kubectl -n blueprint patch configmap blueprint-flags --type merge \
  -p "$(jq -n --rawfile f /tmp/flags.json '{data: {"flags.json": $f}}')"
```

- **Lasting changes go through Git**: the next `helm upgrade` writes the chart's `flags` values back, so a patched ConfigMap holds until the next deploy. Each Micro node is its own cluster: patch both.
- **Argo CD**: with `selfHeal` (`deploy/argocd`) Argo CD puts a patched ConfigMap back at once; there, change `flags` in Git.
- **Compose containers** (`deploy/compose/dev.yml`) have no flag file and use the code defaults unless `APP__FLAGS__FILE` names a mounted one; a missing or invalid file is logged once.
- **Defaults**: a flag that guards a new feature defaults to off in code; a kill switch for an existing one (`board-search`) defaults to on, so a target without a flag file (fly.io) behaves as before.
- **Other providers**: a flagd daemon, OFREP or a vendor (LaunchDarkly, AWS AppConfig and others) is another OpenFeature provider; the calls in the code stay. COMPROMISE: flagd's own Rust provider needs `protoc` at build time even for files, so `blueprint_core::flags::FileProvider` reads the file and evaluates it with flagd's engine (`flagd-evaluation-engine`).
- The front end has its own flag file and keys (see its README): flipping `board-search` here does not hide its search box.

### 3-5m. Post caching (HTTP)

The post list, a post and its comments (`GET`, status 200) are cached by HTTP rules only; board keeps no server-side cache. Each answer carries a weak `ETag` (a hash of the body) and `Vary: Authorization`:

- A guest (no `x-user-id` from the edge) gets `Cache-Control: public, max-age=30, stale-while-revalidate=30`, so a shared cache may keep it; the web app's CDN keeps it once its server adds `Vercel-CDN-Cache-Control` for guests.
- A member gets `private, no-cache`: the browser keeps it but asks again each time.
- A request whose `If-None-Match` matches the current tag gets `304` with no body.

```sh
curl -si $GW/api/v1/posts | grep -iE '^(etag|cache-control|vary):'
curl -si $GW/api/v1/posts -H 'if-none-match: W/"<the etag>"' | head -1   # HTTP/1.1 304 Not Modified
```

- The body is the same for guests and members, so the tag is too; a member's read never lands in a shared cache.
- **Bounded staleness**: a guest can see a post, an edit, a hidden post or a nickname up to 60 seconds late (30 fresh, 30 served while revalidating). Members and authors see their own writes at once.
- Search, admin routes, writes, errors and `HEAD` are not cached. A server-side cache (Redis) waits until load measurements show the database needs one.

### 3-5n. Post likes

A member likes a post with `PUT /api/v1/posts/{id}/like` and takes it back with `DELETE`; both answer `204` and repeating one changes nothing. Posts, the list and search results carry `likeCount`; `GET /api/v1/me/likes?postIds=<id>,<id>` (at most 50) answers which of them the member likes, in the order asked.

```sh
curl -si -X PUT "$GW/api/v1/posts/$POST/like" -H "Authorization: Bearer $TOKEN" | head -1   # 204
curl -s "$GW/api/v1/me/likes?postIds=$POST" -H "Authorization: Bearer $TOKEN"              # {"postIds":["..."]}
curl -s "$GW/api/v1/posts/$POST" | jq .likeCount
```

- **Storage**: a row per like in `post_likes` (deleted when taken back) and the count in `posts.like_count`, changed in the same transaction by `like_count = like_count + 1` (or `- 1`) only when a row was added (or removed). A like is not a post change: no event, no new `updated_at`, no reindexing.
- **Busy posts** (hot row): every like of a post updates the same row. On PostgreSQL a like waits at most 500 ms for that row's lock (`SET LOCAL lock_timeout`), then answers `503` with `Retry-After: 1` and adds 1 to `board_like_lock_timeouts_total` on `/metrics`. A `503` without `Retry-After` means the member check (Redis) did not answer. The edge limits likes to 30 a minute per client (`services.board.routes.like.perMinute`), each Envoy replica on its own.
- **Alert**: where Prometheus scrapes `/metrics`, the chart's PrometheusRule raises the ticket `BlueprintLikeLockTimeouts` when the counter grew within 30 minutes for 15 minutes in a row.
- **Compromise**: on the Oracle Micro nodes nothing scrapes `/metrics`, so the counter has no alarm there; busy posts show up only as `5xx` in the load balancer's alarms. The count a guest sees can be up to a minute old (3-5m).
- **Purged members**: when board receives a member's `deleted` event (3-5d), it removes that member's likes and lowers the counts, one post at a time; a redelivered event removes nothing twice. A withdrawn member who can still restore keeps them.
- **Next steps, if busy posts become common**: count from events in batches (the outbox and broker already exist), then split the counter over several rows. Neither is built.

### 3-5o. Language of a member

Each member has a `locale` (`ko`, the default, or `en`) that decides the language of their mail and push notifications. `POST /api/v1/users` and the first sign-in with a provider take an optional `locale`; `PATCH /api/v1/users/me` with `{"locale":"en"}` changes it, and an unknown value is a 400. To add a language, add a value to `Locale` in `services/user/domain` and a folder of templates in `services/user/adapters/templates/mail`.

### 3-5p. Reports of posts

A member reports someone else's post with `POST /api/v1/posts/{id}/reports`; the answer is `204`, also when the member reported it before. When 3 members (`APP__REPORTS__HIDE_THRESHOLD`) have open reports on a post, it is hidden until an admin decides.

```sh
curl -si -X POST "$GW/api/v1/posts/$POST/reports" -H "Authorization: Bearer $TOKEN" -H "$JSON" -d '{"reason":"spam"}' | head -1   # 204
curl -s "$GW/api/v1/admin/posts?reported=true" -H "authorization: Bearer $ADMIN" | jq '.items[] | {id, hiddenAt, openReports}'
```

- **Reasons**: `spam`, `abuse`, `sexual`, `privacy`, `illegal`, `other`. Admins see how many reports give each reason (`reportReasons` of one post), not who reported.
- **Deciding**: `POST /api/v1/admin/posts/{id}/hide` settles the open reports and keeps the post hidden; `POST /api/v1/admin/posts/{id}/reports/dismiss` settles them and shows the post again if they hid it, but not a post an admin hid meanwhile. Both take a reason, and the audit entry carries the number of reports settled.
- **After a decision**: settled reports no longer count and a member reports a post once, so hiding it again takes new reports from other members, also when the author has edited it since.
- **Limits**: a report takes the post row's lock like a like (3-5n), with the same `503` and `Retry-After: 1` on a busy post, but without a counter. The edge allows 10 reports a minute per client.
- **Rollback**: a release from before reports leaves them open when an admin shows a post again, so one more report can hide it once the newer release is back. Its hide leaves them open too, so a later dismissal shows the post: `hide` it again first.
- **Purged members**: their reports are removed with their likes (3-5n); a post they helped to hide stays hidden, found with `status=hidden`. Without open reports left, only `unhide` shows it.

### 3-6. Clean up

```sh
# Ctrl+C in each service terminal (you see the graceful shutdown log)
docker compose -f deploy/compose/dev.yml down        # keeps the data (stops Envoy too)
docker compose -f deploy/compose/dev.yml down -v     # deletes the data as well
rm -rf .data                                         # deletes the SQLite files
```

---

## 4. Local Kubernetes (minikube + Helm)

Details are in [deploy-k8s.md](deploy-k8s.md). This section only lists the commands in order.

### 4-1. Prepare the cluster

```sh
minikube start --cni=calico
minikube addons enable registry
kubectl get nodes
kubectl -n kube-system get pods -l k8s-app=calico-node
```

Expected: `minikube   Ready`, `calico-node-xxxxx   1/1 Running`.

If you already have a cluster without Calico, run `minikube delete` and start again: the CNI cannot change after creation. Without Calico, NetworkPolicies exist but block nothing.

The entry point is Envoy Gateway (Gateway API instead of Ingress). Install it once per cluster.

```sh
helm install eg oci://docker.io/envoyproxy/gateway-helm --version v1.10.1 \
  -n envoy-gateway-system --create-namespace
kubectl wait --timeout=5m -n envoy-gateway-system deployment/envoy-gateway --for=condition=Available
kubectl apply -f deploy/k8s/gatewayclass.yaml
kubectl get gatewayclass eg
```

Expected: `eg   gateway.envoyproxy.io/gatewayclass-controller   True`.

The Docker daemon pushes the images. Docker Desktop's daemon runs in a VM, so its `localhost` is not your Mac, and a push cannot reach port 5000 opened on the Mac with `kubectl port-forward`. Run a relay container that connects the daemon's `localhost:5000` to the minikube registry ([minikube registry docs](https://minikube.sigs.k8s.io/docs/handbook/registry/)).

```sh
docker run -d --name mbr-registry-relay --network=host alpine:3.25 \
  sh -c "apk add --no-cache socat && socat TCP-LISTEN:5000,reuseaddr,fork TCP:$(minikube ip):5000"
```

Check: `docker run --rm --network=host curlimages/curl -s localhost:5000/v2/_catalog` -> `{"repositories":[]}`. Do not `curl localhost:5000` from the Mac directly: the macOS AirPlay receiver uses port 5000 and answers instead.

### 4-2. Values file

```sh
cat .env.prod.sample deploy/minikube/env.sample > .env.k8s
```

The defaults point at the compose database, RabbitMQ and Redis from section 3 through `host.minikube.internal` (same accounts as compose). 3-1 must be running.

### 4-3. Deploy

```sh
scripts/k8s/deploy.sh
```

It builds two images (user, board), pushes them to the registry, creates the Secret and ConfigMap, then runs `helm upgrade --install`. The first build takes several minutes.

**Check**

```sh
kubectl -n blueprint get pods
helm -n blueprint list
```

Expected: four pods (two per service) `Running`, `READY 1/1`. The migration Jobs are deleted after they succeed.

Check the entry point too.

```sh
kubectl -n blueprint get gateway,httproute
kubectl -n blueprint get securitypolicy,clienttrafficpolicy
kubectl -n envoy-gateway-system get pods
```

Expected: Gateway `PROGRAMMED True`, one HTTPRoute, two policies, and an `envoy-blueprint-blueprint-...` pod `Running`.

Check the security settings.

```sh
kubectl get ns blueprint --show-labels            # pod-security.kubernetes.io/enforce=restricted
kubectl -n blueprint get networkpolicy,pdb
```

Expected: four NetworkPolicies (`blueprint-default-deny`, `blueprint-egress`, `user-ingress`, `board-ingress`) and two PDBs.

See that the NetworkPolicies really block. A temporary pod in the same namespace that calls user directly must fail (user's HTTP accepts only the Envoy Gateway namespace).

```sh
kubectl -n blueprint run np-test --rm -i --restart=Never --image=curlimages/curl \
  --overrides='{"spec":{"securityContext":{"runAsNonRoot":true,"runAsUser":100,"seccompProfile":{"type":"RuntimeDefault"}},"containers":[{"name":"np-test","image":"curlimages/curl","args":["-sS","-m","5","http://user:8082/health/live"],"securityContext":{"allowPrivilegeEscalation":false,"capabilities":{"drop":["ALL"]}}}]}}'
```

Expected: an error such as `Connection timed out` (blocked). `--overrides` is long because the namespace is `restricted`, so even a temporary pod must follow its rules.

### 4-4. Connect

```sh
minikube tunnel                                   # separate terminal; may ask for your password
kubectl -n envoy-gateway-system get svc           # EXTERNAL-IP of envoy-blueprint-... (usually 127.0.0.1)
echo "127.0.0.1 blueprint.local" | sudo tee -a /etc/hosts
curl -s http://blueprint.local/api/v1/posts       # {"items":[],...}
```

Run the commands of 3-5 with `GW=http://blueprint.local` to try the same features.

### 4-5. Clean up

```sh
helm -n blueprint uninstall blueprint
helm -n envoy-gateway-system uninstall eg        # to remove Envoy Gateway too
docker rm -f mbr-registry-relay
minikube stop
```

---

## 5. Deploy to fly.io

Details are in [deploy-fly.md](deploy-fly.md).

### 5-0. Cost and trial limits (read first)

Three fly.io machines are not "free": three is the Free plan's machine cap.
- No card: a one-time $1 credit (7 days). Machines are stopped every 5 minutes; the next request starts them again.
- Card on file: $5 credit a month. Above it, the whole month's usage is billed at list price.
- Estimate: user always on about $2.19/month, plus edge and board running time. All three always on: about $6.57/month.

Sources and arithmetic: [cost and trial limits in deploy-fly.md](deploy-fly.md#cost-and-trial-limits).

### 5-1. Sign up for external services (free plans)

| Service | What to do | `.env.prod` keys |
|---|---|---|
| Supabase | Two projects (user, board). Copy Connect > Session pooler (5432) | `USER_DATABASE_URL`, `BOARD_DATABASE_URL` |
| CloudAMQP | One free instance (Loyal Lemming, LavinMQ). Instance > Details > AMQP URL | `AMQP_URL` |
| Redis Cloud | One free database. The `redis://...` part of Connect > redis-cli. Set the data eviction policy to `noeviction` (see below) | `REDIS_URL` |
| Grafana Cloud (recommended) | OTLP endpoint and Authorization header; receives traces and logs | `OTLP_ENDPOINT`, `OTLP_AUTHORIZATION` |
| Aiven (optional) | A free OpenSearch service for post search (3-5h). Copy the Service URI; Aiven has no nori, so use `icu`. A free service powers off after a while without activity (Aiven mails a notice first; power it on in the console): search answers 503 until then, so rebuild the index afterwards. Limits: 4 GB RAM, 20 GB disk, 50 connections, 2 shards | `APP__SEARCH__ENABLED=true`, `APP__SEARCH__URL`, `APP__SEARCH__ANALYZER=icu` |
| Bonsai (optional) | OpenSearch cluster for shipping logs, besides Grafana Cloud. URL with credentials | `OPENSEARCH_URL` |
| Sentry (optional) | Project DSN | `SENTRY_DSN` |

**Redis eviction policy**: Redis keeps only data with a lifetime (refresh tokens for 14 days, sign-in counts, recovery codes, `Idempotency-Key` answers for an hour; [idempotency.md](idempotency.md)), so every key has a TTL. A free Redis Cloud database is created with `volatile-lru`, which evicts keys that have a TTL once its 30 MB are full: refresh tokens would be dropped and members signed out. Set Database > Configuration > Data eviction policy to `noeviction`; a full database then refuses new writes (sign-ins fail with an error) instead of dropping sessions. Check it with:

```sh
docker run --rm -e U="$REDIS_URL" redis:8-alpine sh -c 'redis-cli -u "$U" --no-auth-warning INFO memory | grep -E "maxmemory_policy|used_memory_human"'
```

Expected: `maxmemory_policy:noeviction`.

### 5-2. Write `.env.prod`

```sh
cat .env.prod.sample deploy/fly/env.sample > .env.prod
chmod 600 .env.prod
open -e .env.prod          # fill in the values in an editor
```

Append `?sslmode=require` to the Supabase strings, and keep the single quotes around a URL. If a password has URL special characters (`@ : / ? #`), generate a new one with letters and digits only in the dashboard.

To deploy to a fly account other than the one `fly auth login` chose, set `FLY_API_TOKEN="<fly tokens create org>"` (keep the quotes: the token contains a space).

Deployed before this file had its name? It was `.env.fly`, and the repository secret was `ENV_FLY`. Rename it (`mv .env.fly .env.prod`), register the new secret (`gh secret set ENV_PROD < .env.prod`), then delete the old one (`gh secret delete ENV_FLY`).

**Check**: see that the values really connect (passed as variables so passwords stay off the screen).

```sh
set -a; . ./.env.prod; set +a
docker run --rm -e U="$USER_DATABASE_URL" postgres:17-alpine sh -c 'psql "$U" -tc "select 1"'
docker run --rm -e U="$BOARD_DATABASE_URL" postgres:17-alpine sh -c 'psql "$U" -tc "select 1"'
docker run --rm -e U="$REDIS_URL" redis:8-alpine sh -c 'redis-cli -u "$U" ping'
docker run --rm -e U="$AMQP_URL" python:3-alpine python -c 'import os,ssl,socket,urllib.parse as p; u=p.urlparse(os.environ["U"]); s=socket.create_connection((u.hostname, u.port or 5671), 5); s=ssl.create_default_context().wrap_socket(s, server_hostname=u.hostname); s.sendall(b"AMQP\x00\x00\x09\x01"); print("AMQP" if s.recv(8)[:1]==b"\x01" else "no")'
```

Expected: `1`, `1`, `PONG`, `AMQP`.

### 5-3. Deploy

```sh
scripts/fly/deploy.sh
```

Order: create apps -> migrations -> secrets -> user, board (private) -> edge (public, Envoy). fly's remote builder builds the images. The edge renders its Envoy config just before the deploy and bakes it into the image. The last line prints `edge: https://<prefix>-edge.fly.dev`.

To call the API from a browser (for example Next.js on Vercel), put the origins, comma-separated, in `CORS_ALLOWED_ORIGINS` in `.env.prod` and run `scripts/fly/deploy.sh edge` again.

If the app names `mbr-*` are taken, change `FLY_APP_PREFIX` in `.env.prod` and run again.

**Check**

```sh
fly status -a mbr-user      # one machine started
fly ips list -a mbr-user    # private (Flycast) address only
fly status -a mbr-edge
curl -s https://mbr-edge.fly.dev/health/ready     # ok
```

Then run the commands of 3-5 with `GW=https://mbr-edge.fly.dev`.

### 5-4. Logs and redeploys

```sh
fly logs -a mbr-edge                 # live logs (Ctrl+C to stop)
scripts/fly/deploy.sh edge           # redeploy one app
fly secrets list -a mbr-user         # secret names (values stay hidden)
```

### 5-5. Stop the machines after testing (stop the cost)

When testing rather than running for real, stop the machines as soon as you are done. Stopped machines cost no CPU or memory (only a small rootfs disk charge, see 5-0).

```sh
# stop the machines of all three apps
for a in mbr-edge mbr-board mbr-user; do fly machine stop -a "$a" $(fly machine list -a "$a" -q); done
fly status -a mbr-user       # check: the machine is stopped
```

To test again, start user and board first. user is meant to run all the time, so it does not start on a request. The edge starts on its first request.

```sh
for a in mbr-user mbr-board; do fly machine start -a "$a" $(fly machine list -a "$a" -q); done
curl -s https://mbr-edge.fly.dev/health/ready     # ok
```

A trial account without a card stops machines every 5 minutes. Finish a test within 5 minutes of starting, or start the machines again with the command above.

To remove an app for good, use the command below. It cannot be undone. `fly scale count 0` also **deletes** machines (it does not stop them), so you need a redeploy afterwards.

```sh
fly apps destroy mbr-edge -y
```


### 5-6. Switch the telemetry mode (Alloy sidecar or direct)

The default is the sidecar: every user and board machine also runs a Grafana Alloy container ([observability.md](observability.md)).

**Check**

```sh
fly machine status $(fly machine list -a mbr-user -q) -a mbr-user | grep -i -A3 container
fly logs -a mbr-user --no-tail | grep -i alloy | tail
```

Expected: two containers, `app` and `alloy`. For about 95 seconds after a machine starts, the service log may show `BatchSpanProcessor.ExportError: network error`: Alloy cannot take OTLP yet. It stops after that.

**Caution**: removing a field from the sidecar config (for example one Alloy option) does not remove it from the machine: `fly deploy` merges with the values already there. To remove fields, replace the whole config through the Machines API, as in "Switch to direct" below.

**Switch to direct**

Setting `FLY_TELEMETRY=direct` in `.env.prod` and redeploying looks enough, but on machines already running the sidecar `fly deploy` keeps the container list (fly multi-container machines are experimental). So first change the machine config to a single image, then deploy. Needs `jq` (`brew install jq`).

```sh
app=mbr-user                                   # the same for board
id=$(fly machine list -a "$app" -q)
token=$(fly auth token)
api="https://api.machines.dev/v1/apps/$app/machines/$id"
curl -s -H "Authorization: Bearer $token" "$api" | jq '.config' > /tmp/before.json
# make the app container's image the machine image and drop containers
jq '.image = ([.containers[] | select(.name=="app") | .image][0]) | del(.containers)' \
  /tmp/before.json > /tmp/single.json
curl -s -X POST -H "Authorization: Bearer $token" -H 'Content-Type: application/json' \
  -d "{\"config\": $(cat /tmp/single.json)}" "$api" | jq '.state'
```

Then deploy. Remove the Alloy secrets after changing the machine (removing them first makes the request above fail with "secret not found").

```sh
FLY_TELEMETRY=direct scripts/fly/deploy.sh user
fly secrets unset GRAFANA_OTLP_ENDPOINT GRAFANA_OTLP_AUTH -a mbr-user
```

**Check**: `fly machine status` lists no containers, and the service log shows `otlp=true`.

These steps write down how the whole config was replaced through the Machines API during verification. The commands above were not run exactly as written.

**Back to the sidecar**: remove `FLY_TELEMETRY` from `.env.prod` (default sidecar), then `scripts/fly/deploy.sh user` and `scripts/fly/deploy.sh board`.

### 5-7. Deploy from a fork (GitHub Actions)

The workflow `fly` (`.github/workflows/fly.yml`) builds the images, tests them (`scripts/e2e/images.sh`) and deploys them as tested, so your own machine needs nothing but a browser.

1. Fork this repository on GitHub. In the fork, open the Actions tab and enable workflows.
2. Create the services of 5-1 and a fly.io deploy token (`fly tokens create org`).
3. Fill in `.env.prod` as in 5-2, with `FLY_API_TOKEN` and a `FLY_APP_PREFIX` of your own (fly app names are global). Add `APP__AUTH__JWT__PRIVATE_KEY_PEM`: the line `scripts/gen-jwt-keys.sh` prints, without `export`, single quotes kept (the value has spaces). Without it every run makes a new key and signs everyone out.
4. In the fork: Settings > Secrets and variables > Actions > New repository secret. Name `ENV_PROD`, value the whole file (`gh secret set ENV_PROD < .env.prod`). With mail on, also add the optional secret `SMOKE_EMAIL` (3-5k).
5. Actions > fly > Run workflow. Untick `deploy` to build and test only.
6. The run summary shows `https://<prefix>-edge.fly.dev`. The workflow already ran the smoke test against it. Stop the machines when you are done (5-5).

The same deploy from your machine, with images built locally: `TAG=<tag> SKIP_BUILD=1 scripts/fly/deploy.sh` after tagging them `registry.fly.io/<prefix>-{user,board}:<tag>`.

### 5-8. Two small servers instead of fly.io

The same images also run on two 1 GB servers with Kubernetes behind a load balancer, where a merge to `main` deploys by itself, one server after the other: [deploy-micro.md](deploy-micro.md).

---

## 6. Local CI/CD (Jenkins, Argo CD)

Flow: `git push` -> Jenkins (checks, image build and push) -> Argo CD (syncs the Helm chart with the cluster).

### 6-1. Jenkins

```sh
docker compose -f deploy/compose/ci.yml up -d --build
docker compose -f deploy/compose/ci.yml exec jenkins cat /var/jenkins_home/secrets/initialAdminPassword
```

Open http://localhost:8090 -> enter the password above -> install the suggested plugins -> new Pipeline job, "Pipeline script from SCM", the repository URL, Script Path `deploy/jenkins/Jenkinsfile`.

Jenkins pushes images through the host's Docker daemon. With the relay container from 4-1 running, the default parameter `REGISTRY=localhost:5000` works as is.

The Deploy stage runs only on `main` and tells Argo CD (6-3) about the new tag. After 6-3, make Argo CD reachable from Jenkins and give Jenkins a token.

```sh
kubectl -n argocd port-forward --address 0.0.0.0 svc/argocd-server 8443:443   # separate terminal
kubectl -n argocd get secret argocd-initial-admin-secret -o jsonpath='{.data.password}' | base64 -d
```

Sign in at https://localhost:8443 as `admin` with the password above and get a session token (`argocd login localhost:8443 --insecure`, then `auth-token` in `~/.config/argocd/config`, or `token` in the `/api/v1/session` response). Add it in Jenkins > Credentials as kind "Secret text", ID `argocd-token`. Session tokens expire; for long use, create an account with API key permission and switch to `argocd account generate-token`.

### 6-2. Nexus (optional)

```sh
docker compose -f deploy/compose/ci.yml --profile nexus up -d
```

Nexus is a crates.io cache for the Verify stage only. `USE_NEXUS` defaults to `false`; turn it on per build.

The image is Community Edition; Cargo repositories exist from 3.73.0 ([Sonatype docs](https://help.sonatype.com/en/rust-cargo.html)). A new instance rejects every repository request until the three steps below are done: the EULA (403 before it), anonymous read (401 without it; the `[source]` replacement the Jenkinsfile uses sends no credentials), and the repository.

Do them either all with the commands below or all in the onboarding wizard at http://localhost:8091. The wizard makes you change the admin password and then deletes `admin.password`, so after it set `pw` to the new password.

```sh
pw=$(docker compose -f deploy/compose/ci.yml exec nexus cat /nexus-data/admin.password)
api=http://localhost:8091/service/rest/v1
# 1. EULA: read the license linked in the GET response, then accept it by sending that response back with accepted=true
curl -u "admin:$pw" "$api/system/eula"
curl -u "admin:$pw" -X POST -H 'Content-Type: application/json' "$api/system/eula" \
  -d "$(curl -s -u "admin:$pw" "$api/system/eula" | jq '.accepted=true')"
# 2. Anonymous read
curl -u "admin:$pw" -X PUT -H 'Content-Type: application/json' "$api/security/anonymous" \
  -d '{"enabled":true,"userId":"anonymous","realmName":"NexusAuthorizingRealm"}'
# 3. Cargo proxy repository; the remote URL needs the trailing slash
curl -u "admin:$pw" -X POST -H 'Content-Type: application/json' "$api/repositories/cargo/proxy" \
  -d '{"name":"cargo-proxy","online":true,"storage":{"blobStoreName":"default","strictContentTypeValidation":true},
       "proxy":{"remoteUrl":"https://index.crates.io/","contentMaxAge":1440,"metadataMaxAge":1440},
       "negativeCache":{"enabled":true,"timeToLive":1440},"httpClient":{"blocked":false,"autoBlock":true}}'
curl -s http://localhost:8091/repository/cargo-proxy/config.json   # expect {"dl":...}
```

Then run the Jenkins job with `USE_NEXUS=true`.

COMPROMISE (simplicity): only the Verify stage uses Nexus. The Images stage (`docker build`, cargo-chef) still downloads from crates.io, because the build container cannot resolve the `nexus` compose host and the cargo-chef dependency layer already caches crates between builds. Community Edition limits: 40,000 components or 100,000 requests a day ([Sonatype usage center](https://help.sonatype.com/en/usage-center.html)).

### 6-3. Argo CD

```sh
kubectl create namespace argocd
kubectl apply -n argocd --server-side -f https://raw.githubusercontent.com/argoproj/argo-cd/v3.6.7/manifests/install.yaml
kubectl -n argocd rollout status deploy/argocd-server
kubectl apply -n argocd -f deploy/argocd/application.yaml
kubectl -n argocd get applications
```

Expected: `blueprint` is `Synced`. Secrets are not in Git, so create them first with `scripts/k8s/deploy.sh` from 4-3. The Application's default tag is `latest`, so new pods cannot pull an image until Jenkins sets a commit tag. After a Jenkins Deploy, the pod images become `localhost:5000/mbr-<service>:<commit>`. Until the Gateway has an address (before `minikube tunnel` in 4-4), health stays `Progressing` because of the Gateway.

---

## 7. Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `APP_PROFILE is not set; use one of: local, k8s, fly` right at start | The profile has no default (intended) | `cargo run` sets it. Otherwise set `APP_PROFILE=local` |
| `invalid configuration` at start | A secret variable is missing (for example `APP__DATABASE__URL`) | Check the keys in `.env.sample` and export them |
| `connection refused ... 5432` | The database container is down | Run 3-1 again |
| Sign-in `401` | Wrong password | Check the email and password you signed up with |
| `401` `Jwt verification fails` with a token | Envoy's cached public key differs from user's (keys were regenerated and user restarted) | Restart Envoy with `docker compose -f deploy/compose/dev.yml restart envoy`, or wait 5 minutes (JWKS cache) |
| `503` through the edge | Envoy cannot reach user or board | Check that the services run and, on Docker Desktop, that `host.docker.internal` works |
| `503` on writing or deleting a post or on a file request | File storage is off or does not answer (the detail says which), or board cannot reach Redis (no detail) | Check `APP__STORAGE__ENABLED`, the `file storage failed` warning in board's log, then `APP__EVENTS__REDIS__URL` of board (board also needs Redis to start) |
| `403` on writing or deleting a post or on a file request | The token (not expired yet) of a withdrawn or suspended member | Intended (user listed the member in Redis as `auth:deny:<id>` for the access token lifetime plus 120 seconds) |
| `authorNickname` stays `null` or old | board's consumer is not running, or the copy was never filled | Look for `event consumer started` (queue `user.events.board-service` with RabbitMQ) in board's log (dead letters in `user.events.dlq`); for members from before the copy, run `republish-members` (3-5g) |
| Search answers `503` | Search is off, or the engine does not answer (an Aiven free service powers off without activity) | Check `APP__SEARCH__*` of board and the engine; after a long pause or a power-off, rebuild the index (3-5h) |
| A post is missing from search | The indexer did not run, or the index lost data | Look for `event consumer started` (queue `board.events.board-search`) in board's log and dead letters in `board.events.dlq`; rebuild the index (3-5h) |
| No notifications | The broker is not connected or the consumer did not start | Look for `event consumer started` (and `event consumer disconnected`) in user's log; with RabbitMQ, see the queue `board.events.user-service` and the dead-letter queue `board.events.dlq` in the management UI |
| fly `Could not find App` | App name clash or a typo | Change `FLY_APP_PREFIX` |
| edge `502` after a fly deploy | user failed to start | Look for database or Redis errors in `fly logs -a mbr-user` |
| edge `504` on fly | user or board did not finish starting within the route timeout | Look for startup errors in `fly logs`, or start them with the command in 5-5. To keep them on, add a card (5-0) |
| Flyway `checksum mismatch` | An applied V file was edited | Revert the edit and add a new `V<n>__*.sql` |
| Docker Hub `429 Too Many Requests` | Anonymous pull limit | `docker login`, then retry |

[^12fconfig]: The Twelve-Factor App, III. Config: https://12factor.net/config

---

## 8. Adding a service

`scripts/new-service.sh <name> <port>` adds a service from `templates/service` and registers it in the workspace, the chart, the edge and compose; [add-service.md](add-service.md) covers the steps, what the sample does and the files it leaves to you.

A service is one entry under `services:` in `deploy/helm/blueprint/values.yaml`. The chart makes every Kubernetes resource and edge route from it; no template changes. The comments in that file explain the keys.

```yaml
services:
  shop:
    enabled: true
    image: mbr-shop
    replicas: 2
    port: 8084
    public: true                  # the edge may connect
    routes:
      items: { path: /api/v1/items, public: true }        # no token needed
      orders: { path: /api/v1/orders }                    # members only
      checkout: { path: /api/v1/orders/checkout, match: Exact, method: POST, perMinute: 10 }
    jobs:
      expire-carts: { schedule: "0 4 * * *" }             # runs `server expire-carts`
    existingSecret: shop-secrets
    migrations: true
    resources:
      requests: { cpu: 50m, memory: 64Mi }
      limits: { memory: 256Mi }
```

COMPROMISE: fly.io and local runs use a static Envoy config, so the routes are written a second time in `deploy/envoy/envoy.yaml.tmpl` (token rule, route and limit). `scripts/envoy/test-limits.sh` sends real requests and fails when the two differ.
