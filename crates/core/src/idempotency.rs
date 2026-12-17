//! The `Idempotency-Key` request header (IETF draft-ietf-httpapi-idempotency-key-header-09)
//! for the POST routes a profile lists under `idempotency.routes`.
//!
//! A first request with a key runs once; a retry with the same key and the
//! same request gets the stored answer again (`idempotent-replayed: true`).
//! The same key with another request answers 422, a retry while the first
//! still runs 409, and a route marked `required` answers 400 without a key.
//! Keys are scoped per service and per member (`x-user-id`, or `anonymous`
//! before sign-in). A 5xx answer is not stored, so it can be retried.
//! See docs/idempotency.md.

pub mod redis;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::Instrument;

use crate::config::{EmbeddedProfiles, Profile, load_for};
use crate::error::Problem;
use crate::http::USER_ID_HEADER;

/// The request header.
pub const HEADER: &str = "idempotency-key";
/// Set on an answer that was stored by an earlier request with the same key.
pub const REPLAYED_HEADER: &str = "idempotent-replayed";

/// Largest request body read to compute the fingerprint: axum's default limit.
const MAX_REQUEST_BYTES: usize = 2 << 20;
/// Largest answer body kept for a replay: holds a post of 20,000 characters.
const MAX_STORED_BODY_BYTES: usize = 128 << 10;
const MAX_KEY_LEN: usize = 255;
/// Answer headers kept with the stored body.
const REPLAYED_HEADERS: [HeaderName; 2] = [header::CONTENT_TYPE, header::LOCATION];

#[derive(Debug, Clone, Deserialize)]
pub struct IdempotencyConfig {
    #[serde(default = "enabled")]
    pub enabled: bool,
    /// How long a finished request's answer is kept for replay.
    #[serde(default = "default_ttl")]
    pub ttl_secs: u64,
    /// How long a request in flight holds its key; frees the key of a process that died.
    #[serde(default = "default_lock_ttl")]
    pub lock_ttl_secs: u64,
    #[serde(default)]
    pub routes: Vec<IdempotentRoute>,
}

impl Default for IdempotencyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            ttl_secs: default_ttl(),
            lock_ttl_secs: default_lock_ttl(),
            routes: Vec::new(),
        }
    }
}

fn enabled() -> bool {
    true
}
fn default_ttl() -> u64 {
    3_600
}
fn default_lock_ttl() -> u64 {
    60
}

/// A route that honors the header: its method and its axum path template.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct IdempotentRoute {
    pub method: String,
    pub path: String,
    /// A request without the header answers 400.
    #[serde(default)]
    pub required: bool,
    /// Top-level JSON body fields left out of the fingerprint, such as a
    /// password, so no fast hash of them is stored.
    #[serde(default)]
    pub fingerprint_skips: Vec<String>,
}

impl IdempotentRoute {
    fn matches(&self, method: &Method, path: &str) -> bool {
        self.path == path && self.method.eq_ignore_ascii_case(method.as_str())
    }
}

/// The `idempotency.routes` of a service's profiles, read from the `local`
/// profile without the environment, so the API document is the same
/// wherever it is built.
pub fn routes_of(profiles: &EmbeddedProfiles) -> Vec<IdempotentRoute> {
    #[derive(Deserialize)]
    struct Only {
        #[serde(default)]
        idempotency: IdempotencyConfig,
    }
    load_for::<Only>(profiles, Profile::Local, Some(HashMap::new()))
        .map(|o| o.idempotency)
        .ok()
        .filter(|c| c.enabled)
        .map(|c| c.routes)
        .unwrap_or_default()
}

#[derive(Debug, thiserror::Error)]
#[error("idempotency store: {0}")]
pub struct StoreError(pub String);

pub type StoreFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, StoreError>> + Send + 'a>>;

/// Where keys and stored answers live. Every entry expires after its ttl;
/// the store must not evict entries before that.
pub trait IdempotencyStore: Send + Sync + 'static {
    /// Saves `value` for `ttl` when `key` is free and answers `None`;
    /// otherwise answers the value `key` holds.
    fn insert_or_get<'a>(
        &'a self,
        key: &'a str,
        value: &'a str,
        ttl: Duration,
    ) -> StoreFuture<'a, Option<String>>;
    /// Replaces the value with `value` for `ttl` while `key` still holds `expected`.
    fn replace<'a>(
        &'a self,
        key: &'a str,
        expected: &'a str,
        value: &'a str,
        ttl: Duration,
    ) -> StoreFuture<'a, bool>;
    /// Deletes `key` while it still holds `expected`.
    fn remove<'a>(&'a self, key: &'a str, expected: &'a str) -> StoreFuture<'a, bool>;
}

/// What a key holds.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Record {
    InFlight {
        fingerprint: String,
        token: String,
    },
    Done {
        fingerprint: String,
        status: u16,
        headers: Vec<(String, String)>,
        body: Option<String>,
    },
}

impl Record {
    fn fingerprint(&self) -> &str {
        match self {
            Record::InFlight { fingerprint, .. } | Record::Done { fingerprint, .. } => fingerprint,
        }
    }
}

/// The middleware's settings and store, shared by every request.
pub struct Idempotency {
    service: &'static str,
    store: Arc<dyn IdempotencyStore>,
    ttl: Duration,
    lock_ttl: Duration,
    routes: Vec<IdempotentRoute>,
}

impl Idempotency {
    pub fn new(
        service: &'static str,
        store: Arc<dyn IdempotencyStore>,
        cfg: &IdempotencyConfig,
    ) -> Self {
        Self {
            service,
            store,
            ttl: Duration::from_secs(cfg.ttl_secs),
            lock_ttl: Duration::from_secs(cfg.lock_ttl_secs),
            routes: cfg.routes.clone(),
        }
    }

    /// Adds the middleware to every route of `router` (a route layer, so
    /// the matched path is known); routes not listed pass through.
    pub fn apply(self: Arc<Self>, router: Router) -> Router {
        router.route_layer(axum::middleware::from_fn_with_state(self, handle))
    }

    fn route(&self, method: &Method, path: &str) -> Option<&IdempotentRoute> {
        self.routes.iter().find(|r| r.matches(method, path))
    }
}

/// [`Idempotency::apply`] when `cfg.enabled`, `router` unchanged otherwise.
pub fn apply(
    router: Router,
    service: &'static str,
    store: Arc<dyn IdempotencyStore>,
    cfg: &IdempotencyConfig,
) -> Router {
    if !cfg.enabled || cfg.routes.is_empty() {
        return router;
    }
    Arc::new(Idempotency::new(service, store, cfg)).apply(router)
}

async fn handle(State(idem): State<Arc<Idempotency>>, req: Request, next: Next) -> Response {
    let Some(path) = req.extensions().get::<MatchedPath>().map(|p| p.as_str()) else {
        return next.run(req).await;
    };
    let Some(route) = idem.route(req.method(), path) else {
        return next.run(req).await;
    };
    let key = match parse_key(req.headers()) {
        Ok(Some(key)) => key,
        Ok(None) if route.required => {
            return problem(StatusCode::BAD_REQUEST, "Idempotency-Key is missing");
        }
        Ok(None) => return next.run(req).await,
        Err(detail) => return problem(StatusCode::BAD_REQUEST, detail),
    };
    let subject = req
        .headers()
        .get(USER_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
        .unwrap_or("anonymous")
        .to_string();

    let too_large = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<usize>().ok())
        .is_some_and(|n| n > MAX_REQUEST_BYTES);
    if too_large {
        return Problem::new(StatusCode::PAYLOAD_TOO_LARGE, None).into_response();
    }
    let (parts, body) = req.into_parts();
    let Ok(body) = axum::body::to_bytes(body, MAX_REQUEST_BYTES).await else {
        return problem(
            StatusCode::BAD_REQUEST,
            "the request body could not be read",
        );
    };
    let target = parts
        .uri
        .path_and_query()
        .map_or(parts.uri.path(), |p| p.as_str());
    let fingerprinted = without_fields(&body, &route.fingerprint_skips);
    let fingerprint = fingerprint(parts.method.as_str(), target, &subject, &fingerprinted);
    let store_key = format!("idem:{}:{subject}:{key}", idem.service);
    let req = Request::from_parts(parts, Body::from(body));

    // Apart from the connection, from taking the key to storing the answer:
    // a client that goes away leaves neither a key held for nothing nor a
    // write whose answer its retry cannot get.
    let task = tokio::spawn(
        async move { run_once(&idem, store_key, fingerprint, req, next).await }.in_current_span(),
    );
    task.await
        .unwrap_or_else(|e| Problem::internal(format!("idempotent request: {e}")).into_response())
}

/// Takes the key, runs the request and stores its answer; or answers what
/// the key already holds.
async fn run_once(
    idem: &Idempotency,
    store_key: String,
    fingerprint: String,
    req: Request,
    next: Next,
) -> Response {
    let in_flight = match serde_json::to_string(&Record::InFlight {
        fingerprint: fingerprint.clone(),
        token: uuid::Uuid::now_v7().to_string(),
    }) {
        Ok(v) => v,
        Err(e) => return Problem::internal(e).into_response(),
    };
    match idem
        .store
        .insert_or_get(&store_key, &in_flight, idem.lock_ttl)
        .await
    {
        Ok(None) => {}
        Ok(Some(held)) => return answer_held(&held, &fingerprint),
        Err(e) => return unavailable(e),
    }
    let held = Held {
        store: idem.store.clone(),
        key: store_key,
        value: in_flight,
    };
    match tokio::spawn(next.run(req).in_current_span()).await {
        Ok(res) => finish(held, fingerprint, idem.ttl, res).await,
        Err(e) => {
            held.release().await;
            Problem::internal(format!("idempotent request: {e}")).into_response()
        }
    }
}

/// Answers a key that is held: 422 for another request, else 409 while in
/// flight or the stored answer.
fn answer_held(held: &str, fingerprint: &str) -> Response {
    let record: Record = match serde_json::from_str(held) {
        Ok(r) => r,
        Err(e) => {
            return Problem::internal(format!("stored idempotency record: {e}")).into_response();
        }
    };
    if record.fingerprint() != fingerprint {
        return problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Idempotency-Key is already used for another request",
        );
    }
    match record {
        Record::InFlight { .. } => problem(
            StatusCode::CONFLICT,
            "A request is outstanding for this Idempotency-Key",
        ),
        Record::Done {
            status,
            headers,
            body,
            ..
        } => replay(status, &headers, body),
    }
}

fn replay(status: u16, headers: &[(String, String)], body: Option<String>) -> Response {
    let mut res = Response::new(Body::from(body.unwrap_or_default()));
    *res.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let out = res.headers_mut();
    for (name, value) in headers {
        if let (Ok(n), Ok(v)) = (
            HeaderName::try_from(name.as_str()),
            HeaderValue::try_from(value.as_str()),
        ) {
            out.append(n, v);
        }
    }
    out.insert(REPLAYED_HEADER, HeaderValue::from_static("true"));
    res
}

/// Answers a retry can get differently: server errors, 401, 408 and 429.
fn retryable(status: StatusCode) -> bool {
    status.is_server_error()
        || matches!(
            status,
            StatusCode::UNAUTHORIZED | StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
        )
}

/// Stores the answer for replay, or frees the key when a retry may answer
/// differently.
async fn finish(held: Held, fingerprint: String, ttl: Duration, res: Response) -> Response {
    if retryable(res.status()) {
        held.release().await;
        return res;
    }
    let (parts, body) = res.into_parts();
    let body = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(b) => b,
        Err(e) => {
            held.release().await;
            return Problem::internal(format!("reading the answer: {e}")).into_response();
        }
    };
    // A larger or binary answer is replayed with its status and `Location` only.
    let kept = (body.len() <= MAX_STORED_BODY_BYTES)
        .then(|| String::from_utf8(body.to_vec()).ok())
        .flatten();
    let mut headers = kept_headers(&parts.headers);
    if kept.is_none() {
        headers.retain(|(name, _)| name != header::CONTENT_TYPE.as_str());
    }
    let record = Record::Done {
        fingerprint,
        status: parts.status.as_u16(),
        headers,
        body: kept,
    };
    match serde_json::to_string(&record) {
        Ok(done) => match held.store.replace(&held.key, &held.value, &done, ttl).await {
            Ok(true) => {}
            Ok(false) => tracing::warn!("idempotency key expired before the request finished"),
            // The answer still goes out; the key frees itself after lock_ttl_secs.
            Err(e) => tracing::warn!(error = %e, "storing the idempotent answer failed"),
        },
        Err(e) => tracing::warn!(error = %e, "encoding the idempotent answer failed"),
    }
    Response::from_parts(parts, Body::from(body))
}

fn kept_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    REPLAYED_HEADERS
        .iter()
        .flat_map(|name| {
            headers.get_all(name).iter().filter_map(move |v| {
                v.to_str()
                    .ok()
                    .map(|v| (name.as_str().to_string(), v.to_string()))
            })
        })
        .collect()
}

/// A key this request holds in flight.
#[derive(Clone)]
struct Held {
    store: Arc<dyn IdempotencyStore>,
    key: String,
    value: String,
}

impl Held {
    async fn release(&self) {
        if let Err(e) = self.store.remove(&self.key, &self.value).await {
            tracing::warn!(error = %e, "freeing an idempotency key failed");
        }
    }
}

/// The key of an `Idempotency-Key` header: a Structured Fields string
/// (`"..."`, RFC 9651), or the same characters unquoted. `None` when absent.
fn parse_key(headers: &HeaderMap) -> Result<Option<String>, &'static str> {
    let mut values = headers.get_all(HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err("Idempotency-Key is given more than once");
    }
    let raw = value
        .to_str()
        .map_err(|_| "Idempotency-Key is not visible ASCII")?
        .trim();
    let key = match raw.strip_prefix('"') {
        Some(rest) => rest
            .strip_suffix('"')
            .filter(|k| !k.contains(['"', '\\']))
            .ok_or("Idempotency-Key is not a Structured Fields string")?,
        None => raw,
    };
    let valid = !key.is_empty()
        && key.len() <= MAX_KEY_LEN
        && key
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\');
    if valid {
        Ok(Some(key.to_string()))
    } else {
        Err("Idempotency-Key must be 1 to 255 visible ASCII characters")
    }
}

/// `body` less the top-level `fields` when it is a JSON object, else `body`.
fn without_fields(body: &Bytes, fields: &[String]) -> Bytes {
    if fields.is_empty() {
        return body.clone();
    }
    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(serde_json::Value::Object(mut map)) => {
            for field in fields {
                map.remove(field);
            }
            serde_json::to_vec(&map).map_or_else(|_| body.clone(), Bytes::from)
        }
        _ => body.clone(),
    }
}

/// SHA-256 over the method, the path and query, the member and the body.
fn fingerprint(method: &str, target: &str, subject: &str, body: &Bytes) -> String {
    let mut h = Sha256::new();
    for part in [method.as_bytes(), target.as_bytes(), subject.as_bytes()] {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part);
    }
    h.update(body);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn problem(status: StatusCode, detail: &str) -> Response {
    Problem::new(status, Some(detail.to_string())).into_response()
}

fn unavailable(e: StoreError) -> Response {
    tracing::warn!(error = %e, "idempotency store unavailable");
    Problem::new(StatusCode::SERVICE_UNAVAILABLE, None).into_response()
}

/// Adds the header parameter and the 409 and 422 answers to the listed
/// operations of `doc`.
pub fn document(doc: &mut utoipa::openapi::OpenApi, routes: &[IdempotentRoute]) {
    use utoipa::openapi::path::{ParameterBuilder, ParameterIn};
    use utoipa::openapi::{ContentBuilder, ObjectBuilder, Ref, Required, ResponseBuilder, Type};

    for route in routes {
        let Some(item) = doc.paths.paths.get_mut(&route.path) else {
            continue;
        };
        let op = match route.method.to_ascii_uppercase().as_str() {
            "POST" => item.post.as_mut(),
            "PUT" => item.put.as_mut(),
            "PATCH" => item.patch.as_mut(),
            "DELETE" => item.delete.as_mut(),
            _ => None,
        };
        let Some(op) = op else { continue };
        let param = ParameterBuilder::new()
            .name("Idempotency-Key")
            .parameter_in(ParameterIn::Header)
            .required(if route.required {
                Required::True
            } else {
                Required::False
            })
            .description(Some(
                "A unique key, such as a UUID, as a Structured Fields string. A retry with the same key and request gets the first answer again; see docs/idempotency.md.",
            ))
            .schema(Some(
                ObjectBuilder::new()
                    .schema_type(Type::String)
                    .min_length(Some(1))
                    .max_length(Some(MAX_KEY_LEN + 2)),
            ))
            .build();
        op.parameters.get_or_insert_default().push(param.into());
        for (status, description) in [
            (
                "409",
                "a request with this Idempotency-Key is still running",
            ),
            ("422", "this Idempotency-Key was used for another request"),
        ] {
            let response = ResponseBuilder::new()
                .description(description)
                .content(
                    "application/problem+json",
                    ContentBuilder::new()
                        .schema(Some(Ref::from_schema_name("Problem")))
                        .build(),
                )
                .build();
            op.responses
                .responses
                .entry(status.to_string())
                .or_insert(response.into());
        }
    }
}

/// For tests: fails when the profiles list different routes, or a route
/// names no operation of `doc`.
pub fn check_routes(
    doc: &utoipa::openapi::OpenApi,
    profiles: &EmbeddedProfiles,
) -> Result<(), String> {
    let routes = routes_of(profiles);
    for profile in Profile::ALL {
        #[derive(Deserialize)]
        struct Only {
            #[serde(default)]
            idempotency: IdempotencyConfig,
        }
        let theirs = load_for::<Only>(profiles, profile, Some(HashMap::new()))
            .map_err(|e| e.to_string())?
            .idempotency
            .routes;
        if theirs != routes {
            return Err(format!("profile {profile} lists other idempotency routes"));
        }
    }
    for route in &routes {
        let item = doc.paths.paths.get(&route.path);
        let op = item.and_then(|i| match route.method.to_ascii_uppercase().as_str() {
            "POST" => i.post.as_ref(),
            "PUT" => i.put.as_ref(),
            "PATCH" => i.patch.as_ref(),
            "DELETE" => i.delete.as_ref(),
            _ => None,
        });
        if op.is_none() {
            return Err(format!("no operation {} {}", route.method, route.path));
        }
    }
    Ok(())
}

/// An [`IdempotencyStore`] in process memory: for tests of the middleware and of a
/// service's routes, which need no Redis.
#[derive(Default)]
pub struct MemoryStore {
    entries: Mutex<HashMap<String, (String, Instant)>>,
}

impl MemoryStore {
    fn with_live<T>(&self, f: impl FnOnce(&mut HashMap<String, (String, Instant)>) -> T) -> T {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        map.retain(|_, (_, until)| *until > now);
        f(&mut map)
    }
}

impl IdempotencyStore for MemoryStore {
    fn insert_or_get<'a>(
        &'a self,
        key: &'a str,
        value: &'a str,
        ttl: Duration,
    ) -> StoreFuture<'a, Option<String>> {
        let held = self.with_live(|map| match map.get(key) {
            Some((v, _)) => Some(v.clone()),
            None => {
                map.insert(key.to_string(), (value.to_string(), Instant::now() + ttl));
                None
            }
        });
        Box::pin(async move { Ok(held) })
    }

    fn replace<'a>(
        &'a self,
        key: &'a str,
        expected: &'a str,
        value: &'a str,
        ttl: Duration,
    ) -> StoreFuture<'a, bool> {
        let done = self.with_live(|map| match map.get(key) {
            Some((v, _)) if v == expected => {
                map.insert(key.to_string(), (value.to_string(), Instant::now() + ttl));
                true
            }
            _ => false,
        });
        Box::pin(async move { Ok(done) })
    }

    fn remove<'a>(&'a self, key: &'a str, expected: &'a str) -> StoreFuture<'a, bool> {
        let done = self.with_live(|map| match map.get(key) {
            Some((v, _)) if v == expected => map.remove(key).is_some(),
            _ => false,
        });
        Box::pin(async move { Ok(done) })
    }
}

#[cfg(test)]
mod tests;
