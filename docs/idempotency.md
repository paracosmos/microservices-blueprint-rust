# Idempotency-Key

A client that sends the same POST twice, because it timed out, lost the connection or a user clicked again, must not create two posts or two members. The services follow the IETF draft [The Idempotency-Key HTTP Header Field](https://datatracker.ietf.org/doc/draft-ietf-httpapi-idempotency-key-header/) (revision 09): the client sends a unique key with the request and reuses it for every retry of that request.

```http
POST /api/v1/posts HTTP/1.1
Idempotency-Key: "8e03978e-40d5-43e8-bc93-6894a57f9324"
Content-Type: application/json

{"title":"Hello","content":"First post"}
```

The value is a Structured Fields string (quoted, RFC 9651). The same characters without quotes are accepted and are the same key. A key is 1 to 255 visible ASCII characters; use a random UUID (`crypto.randomUUID()`), never a counter or a time: before sign-in every visitor shares one scope, so a key another visitor can guess can be taken first.

## Behavior

| Request | Answer |
|---|---|
| No header, route optional | Runs as usual; Redis is not asked |
| No header, route `required` | 400, `Idempotency-Key is missing` |
| Malformed or repeated header, or an unreadable body | 400 |
| `Content-Length` over 2 MiB | 413 |
| First request with a key | Runs; the answer is stored |
| Same key, same request, finished | The stored status, `Content-Type`, `Location` and body, with `idempotent-replayed: true`; the handler does not run |
| Same key, same request, still running | 409, `A request is outstanding for this Idempotency-Key` |
| Same key, another request | 422, `Idempotency-Key is already used for another request` |
| Redis does not answer | 503, nothing runs |

Errors are `application/problem+json` like every other error. A 5xx, 401, 408 or 429 answer is not stored: the key is freed and a retry runs again. Other 4xx answers are stored and replayed, since the same request gets the same answer.

**Fingerprint.** "The same request" means the same SHA-256 over the method, the path and query, the member and the body. Headers other than the member are not part of it. A route can leave top-level JSON fields out (`fingerprint_skips`): sign-up leaves out `password`, so Redis holds no fast, unsalted hash of it; a retry with the same key and another password gets the first answer.

**Scope.** Keys are kept per service and per member: the Redis key is `idem:<service>:<member id>:<key>`, with `anonymous` before sign-in (sign-up). One member cannot see or block another member's keys.

**A client that goes away.** Once a key is taken, the handler runs apart from the connection: if the client disconnects or the edge times out (15 to 30 s), the write still finishes and its answer is stored, so the retry gets it instead of writing again.

**Limits.** A finished write can still run twice in three cases, each after the in-flight key expired (`lock_ttl_secs`): the handler took longer than that; Redis failed to store the answer; or the process stopped (a deploy) after the write and before storing its answer, since the shutdown waits for open connections but not for a request whose client already left. Keep handlers well under `lock_ttl_secs`.

**Expiry.** A finished answer is kept for `idempotency.ttl_secs` (1 hour). A request in flight holds its key for `idempotency.lock_ttl_secs` (60 s), longer than the edge's timeouts, so a process that dies frees the key. After the answer expires the same key runs again.

## Where it applies

The routes are listed per service in `config/default.yaml`; every profile must list the same ones (the app's `idempotency_routes_are_the_same_everywhere_and_documented` test), so the OpenAPI document holds wherever it is built.

```yaml
idempotency:
  enabled: true
  ttl_secs: 3600
  lock_ttl_secs: 60
  routes:
    - method: POST
      path: /api/v1/posts/{id}/comments   # the axum path template
      required: false
      fingerprint_skips: []               # top-level JSON fields left out of the fingerprint
```

| Service | Route |
|---|---|
| board | `POST /api/v1/posts`, `POST /api/v1/posts/{id}/comments` |
| user | `POST /api/v1/users` (sign-up) |

All are optional (`required: false`), so clients that send no key keep working. `required: true` makes a route answer 400 without one. The listed operations get the header parameter and the 400, 409 and 422 answers in the OpenAPI document (`blueprint_core::idempotency::document`); with `enabled: false` the document lists none.

The edge lets browsers send the header (`allow_headers`) and read `idempotent-replayed` (`expose_headers`).

## Code

| Path | What |
|---|---|
| `crates/core/src/idempotency.rs` | The middleware (`apply`), the port `IdempotencyStore`, `MemoryStore` for tests, the OpenAPI helper |
| `crates/core/src/idempotency/redis.rs` | `RedisStore`: Lua scripts, so taking a key and replacing or freeing only one's own entry are atomic on any Redis version |

The middleware is a route layer on the service's router, so it sees the matched path template. A service adds it in `main.rs`:

```rust
let app = idempotency::apply(routes, SERVICE, Arc::new(RedisStore::new(redis.clone())), &settings.idempotency);
```

## Redis budget

COMPROMISE (cost): the keys share the events Redis (Redis Cloud free plan, 30 MB, `noeviction`; runbook 5-1) with sessions and the revocation list. An entry is the answer body plus about 200 bytes; a post answer is at most about 80 KB, a comment about 8 KB. One hour of expiry keeps the total small at this traffic. A stored answer holds what the handler answered, so the sign-up entry holds the member's email and nickname for that hour. A larger or binary answer (over 128 KB) is stored without its body and replayed with its status and `Location` only. Redis must not evict keys: an evicted key would let a retry write twice. With more traffic, give the keys a Redis of their own or shorten `ttl_secs`; watch the count of `idem:*` keys and `used_memory` against the limit (runbook 5-1).
