# user-auth

Sign-in, access tokens (RS256 JWT) and the JWKS. It runs inside the user
process but is written like a separate service, so it can be split out later.

| Part | File | What it does |
|---|---|---|
| Ports | `src/port.rs` | `CredentialVerifier` (email and password to member id), `ExternalAccounts` (Google or Apple identity to member id), `TokenIssuer` |
| Tokens | `src/token.rs` | `AuthConfig`, `JwtConfig`, `JwtIssuer` (RS256, JWKS) |
| Routes | `src/http.rs` | `POST /api/v1/auth/signin`, `GET /.well-known/jwks.json` |
| OAuth | `src/oauth.rs` | Google and Apple code exchange, off unless enabled |
| Glue in user | `services/user/adapters/src/credentials.rs` | `LocalCredentials` implements the ports with user's use cases |
| Assembly | `services/user/app/src/main.rs` | merges `user_auth::router(..)` into user's router |

Rules:

- This crate does not depend on `user-domain`, `user-application` or
  `user-adapters` (check with `cargo tree -p user-auth`). Only
  `credentials.rs` and `main.rs` in user know about auth.
- Config is the `auth` block; the only required secret is
  `APP__AUTH__JWT__PRIVATE_KEY_PEM`. auth owns no tables, so there is no
  migration boundary. Password hashes stay with user.
- Tests run without a database, against a fake `CredentialVerifier`.

## Splitting auth into its own service

| Step | Change | Files |
|---|---|---|
| 1 | Add credential RPCs to user (for example `MemberDirectory.VerifyCredentials`, `SignInExternal`); the server calls today's `LocalCredentials` | `crates/proto/.../member_directory.proto`, `services/user/adapters/src/grpc.rs` |
| 2 | Move this crate to `services/auth`, add an `auth-app` binary, implement `CredentialVerifier` with a gRPC client | `services/auth/app/src/main.rs` (new), workspace `Cargo.toml` |
| 3 | Remove the auth router, `auth` config and secret from user | `services/user/app/src/main.rs`, `services/user/config/*.yaml`, `scripts/fly/deploy.sh`, Helm `user-secrets` |
| 4 | Route `/api/v1/auth` and `/.well-known/jwks.json` to auth at the edge | `deploy/envoy/envoy.yaml.tmpl`, Helm `templates/gateway.yaml` (HTTPRoute, remote JWKS backend), `values.yaml` |
| 5 | Add the deployment unit | Helm `values.yaml`, NetworkPolicy (auth to user gRPC), `deploy/fly/auth.toml` (a fourth fly machine, above the Free plan's three) |

The port signatures and `user_auth::router` stay the same; only the port
implementations and where they are assembled change.
