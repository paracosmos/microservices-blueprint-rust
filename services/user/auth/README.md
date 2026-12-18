# user-auth

Sign-in, access tokens (RS256 JWT), rotating refresh tokens and the JWKS.
It runs inside the user process but is written like a separate service, so
it can be split out later.

| Part | File | What it does |
|---|---|---|
| Ports | `src/port.rs` | `Members` (verify or change a password, sign in with Google or GitHub, read a member again), `LocalSignIn` (link an email and password sign-in with a mailed code), `TokenIssuer`, `RefreshTokens` (including ending every session of a member), `SignInThrottle` |
| Tokens | `src/token.rs` | `AuthConfig`, `JwtIssuer` (RS256, JWKS, optional `role` claim) |
| Session store | `src/store.rs` | `RedisSessionStore`: refresh token rotation and reuse detection, per-member session index, per-email sign-in and per-member password change lockout |
| Routes | `src/http.rs` | `POST /api/v1/auth/{signin,refresh,signout,password}`, `GET /.well-known/jwks.json` |
| Local sign-in | `src/local_http.rs` | `POST /api/v1/auth/identities/local{,/code}`: link an email and password sign-in to an account made with a provider |
| OAuth | `src/oauth.rs` | Google and GitHub code exchange with PKCE, off unless enabled |
| TOTP | `src/mfa.rs`, `src/mfa_http.rs` | Second factor (RFC 6238): setup, sign-in code, step-up code, recovery codes, AES-256-GCM sealing with versioned keys; off unless enabled |
| Glue in user | `services/user/adapters/src/credentials.rs` | `LocalCredentials` implements `Members`, `LocalLinks` implements `LocalSignIn`, with user's use cases |
| Assembly | `services/user/app/src/main.rs` | merges `user_auth::router(..)` into user's router |

## Tokens

| Token | Form | Lifetime | Where it is checked |
|---|---|---|---|
| Access | RS256 JWT: `sub`, `iss`, `aud`, `exp`, `jti`, `role` (admins only) | `auth.jwt.access_ttl_secs` (15 min) | the edge proxy, with the JWKS |
| Refresh | 32 random bytes, base64url; Redis keeps only the SHA-256 | `auth.refresh.ttl_secs` (14 days, renewed on each use) | `POST /api/v1/auth/refresh` |

Every token response has the same shape and `Cache-Control: no-store`:

```json
{ "accessToken": "...", "tokenType": "Bearer", "expiresIn": 900,
  "refreshToken": "...", "refreshExpiresIn": 1209600 }
```

- Refresh (`{"refreshToken": "..."}`) spends the token and returns a new
  pair. The member is read again, so a withdrawn member gets 401 and a role
  change takes effect. Presenting a spent token again revokes the whole
  session (RFC 9700 section 4.14.2), except within `auth.refresh.grace_secs`
  (10 s), so two requests that refresh at the same moment both succeed.
- Sign-out (`{"refreshToken": "..."}`) ends the session: 204, also for an
  unknown token. Access tokens already issued stay valid until they expire.
- Sign-in fails with the same 401 for an unknown email and a wrong password,
  and takes the same time for both (a dummy Argon2 check runs for unknown
  emails). Each attempt is counted before the password is checked, and a
  success clears the count. More than `auth.sign_in.max_failures` (5)
  attempts within `auth.sign_in.window_secs` (15 min) lock the email for the
  rest of the window: 429 with `Retry-After`. The edge proxy also limits
  calls per client address.
- COMPROMISE: anyone who knows an email can keep it locked by sending wrong
  passwords. OWASP lists this denial of service; larger systems add
  per-device trust or a CAPTCHA after a few failures. The window is short
  (15 min) and the edge limits each address, which is enough for a starter.
- After a password reset, linking a provider and turning TOTP on answer 423
  with `Retry-After` until every access token from before has expired
  (`SignInMethodHold`; user writes the key).
- Redis should use `maxmemory-policy noeviction` (the Redis Cloud default),
  so live sessions and lock counters are never dropped to free memory.
- Roles: `users.role` is `NULL` or `admin`, granted with SQL only
  (`migrations/user/*/V2__role.sql`). There is no API that grants a role.
- While `auth.mfa.enabled`, an admin's tokens carry `role` only once TOTP is
  on (OWASP Multifactor Authentication Cheat Sheet: MFA for administrative
  accounts). Without TOTP the admin signs in as an ordinary member and
  `GET /api/v1/auth/identities` answers `adminTotpRequired: true`; after
  turning TOTP on, the next sign-in asks for a code and carries the role.
  Each refresh decides again. With MFA off server-wide the role is carried
  as before, since nothing could ask for a second factor.

Two-step sign-in (TOTP, docs/runbook.md 3-5i):

- `auth.mfa.enabled` adds `POST /api/v1/auth/mfa/{verify,totp/setup,totp/activate,recovery-codes}`
  and `DELETE /api/v1/auth/mfa/totp`. A sign-in of a member with TOTP on
  (password or provider) answers 403 with `mfaToken` instead of tokens;
  `/mfa/verify` trades it with a code for the usual pair.
- Changing the password, linking an email and password sign-in, unlinking a
  provider, turning TOTP off and new recovery codes ask a member with TOTP
  on for a code in `X-MFA-Code`. The password or the mailed code is checked
  first, so a typo there spends no one-time code. A missing code answers 403
  with type `urn:blueprint:problem:mfa-code-required`, a wrong one
  `urn:blueprint:problem:mfa-code-wrong`, a wrong current password
  `urn:blueprint:problem:wrong-password`. Wherever a code is asked for, six
  digits are a TOTP code and anything else a recovery code.
- The secret is sealed here (AES-256-GCM, current key
  `APP__AUTH__MFA__ENCRYPTION_KEY` of version `APP__AUTH__MFA__KEY_VERSION`,
  retired keys in `APP__AUTH__MFA__PREVIOUS_KEYS`). The host stores it, the
  last used step and the recovery code hashes through the `Members` port
  (`mfa_account`, `enable_totp`, `disable_totp`, `spend_totp_step`,
  `spend_recovery_code`, `replace_recovery_codes`); auth still owns no table.

Rules:

- This crate does not depend on `user-domain`, `user-application` or
  `user-adapters` (check with `cargo tree -p user-auth`). Only
  `credentials.rs` and `main.rs` in user know about auth.
- Config is the `auth` block; the only required secret is
  `APP__AUTH__JWT__PRIVATE_KEY_PEM`. auth owns no tables, only Redis keys
  under `auth:`. Password hashes stay with user.
- Tests run without a database, against a fake `Members` and an in-memory
  store. `src/store.rs` tests run against Redis when `TEST_REDIS_URL` is set.

## Splitting auth into its own service

| Step | Change | Files |
|---|---|---|
| 1 | Serve the `Members` port from user over gRPC; the server calls today's `LocalCredentials` | A proto crate and a gRPC server adapter in user (new) |
| 2 | Move this crate to `services/auth`, add an `auth-app` binary, implement `Members` with a gRPC client | `services/auth/app/src/main.rs` (new), workspace `Cargo.toml` |
| 3 | Remove the auth router, `auth` config and secret from user | `services/user/app/src/main.rs`, `services/user/config/*.yaml`, `scripts/fly/deploy.sh`, Helm `user-secrets` |
| 4 | Route `/api/v1/auth` and `/.well-known/jwks.json` to auth at the edge | `deploy/envoy/envoy.yaml.tmpl`, Helm `values.yaml` (`routes` and `jwks` move from `services.user` to `services.auth`) |
| 5 | Add the deployment unit | Helm `values.yaml`, NetworkPolicy (a new ingress rule for auth to user gRPC, auth to Redis), `deploy/fly/auth.toml` (a fourth fly machine, above the Free plan's three) |

The port signatures and `user_auth::router` stay the same; only the port
implementations and where they are assembled change.

## Email and password sign-in for an account made with a provider

A member who signed up with Google or GitHub links an email and password
sign-in (the `local` identity) the same way as another provider, while
signed in:

1. `POST /api/v1/auth/identities/local/code`: mails a code to the account
   address (`pwlink:` keys, the recovery code settings). 202 once the mail is
   sent; 409 when a password exists, 429 while the last code is too recent.
2. `POST /api/v1/auth/identities/local` with `{code, password}` (and
   `X-MFA-Code` when TOTP is on): the password policy, then the mailed code,
   then the step-up, then the hold after a password reset (423). The member
   row is locked, the password stored and a `local` identity row written in
   one transaction; the email counts as verified. Sessions stay; a notice
   mail follows.

`GET /api/v1/auth/identities` keeps reporting it as `password: true`; the
`local` row is no provider, so it never shows in `providers` and cannot be
unlinked.
