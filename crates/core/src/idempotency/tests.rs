use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::to_bytes;
use axum::http::Request;
use axum::routing::post;
use tokio::sync::Notify;
use tower::ServiceExt;

use super::*;

struct Calls(AtomicUsize);

fn config(required: bool) -> IdempotencyConfig {
    IdempotencyConfig {
        routes: vec![IdempotentRoute {
            method: "POST".into(),
            path: "/items/{id}".into(),
            required,
            fingerprint_skips: vec!["password".into()],
        }],
        ..IdempotencyConfig::default()
    }
}

/// `/items/{id}` answers 201 with a count of the calls; `/fail` answers 500.
fn app(store: Arc<dyn IdempotencyStore>, required: bool, calls: Arc<Calls>) -> Router {
    let c = calls.clone();
    let router = Router::new()
        .route(
            "/items/{id}",
            post(move |body: String| {
                let n = c.0.fetch_add(1, Ordering::SeqCst) + 1;
                async move {
                    (
                        StatusCode::CREATED,
                        [(header::LOCATION, "/items/1")],
                        format!("{n}:{body}"),
                    )
                }
            }),
        )
        .route("/other", post(|| async { "other" }));
    apply(router, "svc", store, &config(required))
}

fn call(key: Option<&str>, user: Option<&str>, body: &str) -> Request<Body> {
    let mut req = Request::post("/items/7");
    if let Some(k) = key {
        req = req.header(HEADER, k);
    }
    if let Some(u) = user {
        req = req.header(USER_ID_HEADER, u);
    }
    req.body(Body::from(body.to_string())).unwrap()
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = to_bytes(res.into_body(), 1 << 16).await.unwrap();
    (status, headers, String::from_utf8_lossy(&body).into_owned())
}

fn setup(required: bool) -> (Router, Arc<Calls>) {
    let calls = Arc::new(Calls(AtomicUsize::new(0)));
    (
        app(Arc::new(MemoryStore::default()), required, calls.clone()),
        calls,
    )
}

#[tokio::test]
async fn a_retry_with_the_same_key_replays_the_first_answer() {
    let (app, calls) = setup(false);
    let first = send(&app, call(Some("\"k-1\""), Some("u1"), "a")).await;
    let again = send(&app, call(Some("\"k-1\""), Some("u1"), "a")).await;
    assert_eq!(first.0, StatusCode::CREATED);
    assert_eq!(again.0, StatusCode::CREATED);
    assert_eq!(again.2, first.2);
    assert_eq!(again.1[header::LOCATION], "/items/1");
    assert_eq!(again.1[REPLAYED_HEADER], "true");
    assert!(first.1.get(REPLAYED_HEADER).is_none());
    assert_eq!(calls.0.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_unquoted_key_is_the_same_key() {
    let (app, calls) = setup(false);
    send(&app, call(Some("\"k-1\""), Some("u1"), "a")).await;
    let again = send(&app, call(Some("k-1"), Some("u1"), "a")).await;
    assert_eq!(again.1[REPLAYED_HEADER], "true");
    assert_eq!(calls.0.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn the_same_key_with_another_body_is_refused_with_422() {
    let (app, calls) = setup(false);
    send(&app, call(Some("\"k-1\""), Some("u1"), "a")).await;
    let (status, headers, body) = send(&app, call(Some("\"k-1\""), Some("u1"), "b")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(headers[header::CONTENT_TYPE], "application/problem+json");
    assert!(body.contains("another request"), "{body}");
    assert_eq!(calls.0.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn keys_are_kept_apart_per_member() {
    let (app, calls) = setup(false);
    send(&app, call(Some("\"k-1\""), Some("u1"), "a")).await;
    let other = send(&app, call(Some("\"k-1\""), Some("u2"), "a")).await;
    let anonymous = send(&app, call(Some("\"k-1\""), None, "a")).await;
    assert!(other.1.get(REPLAYED_HEADER).is_none());
    assert!(anonymous.1.get(REPLAYED_HEADER).is_none());
    assert_eq!(calls.0.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn without_a_key_every_request_runs_unless_the_route_requires_one() {
    let (app, calls) = setup(false);
    send(&app, call(None, Some("u1"), "a")).await;
    send(&app, call(None, Some("u1"), "a")).await;
    assert_eq!(calls.0.load(Ordering::SeqCst), 2);

    let (app, calls) = setup(true);
    let (status, _, body) = send(&app, call(None, Some("u1"), "a")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("Idempotency-Key is missing"), "{body}");
    assert_eq!(calls.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_malformed_or_repeated_key_is_400() {
    let (app, _) = setup(false);
    for bad in ["\"\"", "\"open", "\"a\\\"b\"", &"x".repeat(256)] {
        let (status, _, _) = send(&app, call(Some(bad), Some("u1"), "a")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
    let req = Request::post("/items/7")
        .header(HEADER, "\"a\"")
        .header(HEADER, "\"b\"")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, req).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn routes_not_listed_pass_through() {
    let (app, _) = setup(true);
    let req = Request::post("/other").body(Body::empty()).unwrap();
    assert_eq!(send(&app, req).await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_request_still_running_makes_a_retry_answer_409() {
    let store: Arc<dyn IdempotencyStore> = Arc::new(MemoryStore::default());
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (e, r) = (entered.clone(), release.clone());
    let router = Router::new().route(
        "/items/{id}",
        post(move || {
            let (e, r) = (e.clone(), r.clone());
            async move {
                e.notify_one();
                r.notified().await;
                StatusCode::CREATED
            }
        }),
    );
    let app = apply(router, "svc", store, &config(false));

    let first = tokio::spawn(send_owned(
        app.clone(),
        call(Some("\"k\""), Some("u1"), "a"),
    ));
    entered.notified().await;
    let (status, _, body) = send(&app, call(Some("\"k\""), Some("u1"), "a")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.contains("outstanding"), "{body}");
    let (status, _, _) = send(&app, call(Some("\"k\""), Some("u1"), "b")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    release.notify_one();
    assert_eq!(first.await.unwrap(), StatusCode::CREATED);
}

async fn send_owned(app: Router, req: Request<Body>) -> StatusCode {
    app.oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn a_server_error_frees_the_key_for_a_retry() {
    let calls = Arc::new(Calls(AtomicUsize::new(0)));
    let c = calls.clone();
    let router = Router::new().route(
        "/items/{id}",
        post(move || {
            let n = c.0.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::CREATED
                }
            }
        }),
    );
    let app = apply(
        router,
        "svc",
        Arc::new(MemoryStore::default()),
        &config(false),
    );
    let first = send(&app, call(Some("\"k\""), Some("u1"), "a")).await;
    let retry = send(&app, call(Some("\"k\""), Some("u1"), "a")).await;
    assert_eq!(first.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(retry.0, StatusCode::CREATED);
    assert_eq!(calls.0.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_client_error_is_stored_like_any_other_answer() {
    let calls = Arc::new(Calls(AtomicUsize::new(0)));
    let c = calls.clone();
    let router = Router::new().route(
        "/items/{id}",
        post(move || {
            c.0.fetch_add(1, Ordering::SeqCst);
            async { Problem::conflict("taken") }
        }),
    );
    let app = apply(
        router,
        "svc",
        Arc::new(MemoryStore::default()),
        &config(false),
    );
    send(&app, call(Some("\"k\""), Some("u1"), "a")).await;
    let (status, headers, _) = send(&app, call(Some("\"k\""), Some("u1"), "a")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(headers[header::CONTENT_TYPE], "application/problem+json");
    assert_eq!(headers[REPLAYED_HEADER], "true");
    assert_eq!(calls.0.load(Ordering::SeqCst), 1);
}

struct Down;

impl IdempotencyStore for Down {
    fn insert_or_get<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: Duration,
    ) -> StoreFuture<'a, Option<String>> {
        Box::pin(async { Err(StoreError("down".into())) })
    }
    fn replace<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
        _: Duration,
    ) -> StoreFuture<'a, bool> {
        Box::pin(async { Err(StoreError("down".into())) })
    }
    fn remove<'a>(&'a self, _: &'a str, _: &'a str) -> StoreFuture<'a, bool> {
        Box::pin(async { Err(StoreError("down".into())) })
    }
}

#[tokio::test]
async fn an_unavailable_store_answers_503_and_runs_nothing() {
    let calls = Arc::new(Calls(AtomicUsize::new(0)));
    let app = app(Arc::new(Down), false, calls.clone());
    let (status, _, _) = send(&app, call(Some("\"k\""), Some("u1"), "a")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(calls.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_expired_answer_lets_the_key_run_again() {
    let calls = Arc::new(Calls(AtomicUsize::new(0)));
    let cfg = IdempotencyConfig {
        ttl_secs: 0,
        ..config(false)
    };
    let c = calls.clone();
    let router = Router::new().route(
        "/items/{id}",
        post(move || {
            c.0.fetch_add(1, Ordering::SeqCst);
            async { StatusCode::CREATED }
        }),
    );
    let app = apply(router, "svc", Arc::new(MemoryStore::default()), &cfg);
    send(&app, call(Some("\"k\""), Some("u1"), "a")).await;
    send(&app, call(Some("\"k\""), Some("u1"), "a")).await;
    assert_eq!(calls.0.load(Ordering::SeqCst), 2);
}

#[test]
fn routes_come_from_the_profiles() {
    let profiles = EmbeddedProfiles {
        default: "idempotency:\n  routes:\n    - method: POST\n      path: /a\n",
        local: "{}\n",
        k8s: "{}\n",
        fly: "{}\n",
    };
    assert_eq!(
        routes_of(&profiles),
        vec![IdempotentRoute {
            method: "POST".into(),
            path: "/a".into(),
            required: false,
            fingerprint_skips: vec![],
        }]
    );
}

#[test]
fn the_document_gains_the_header_and_the_conflict_answers() {
    use utoipa::openapi::path::{HttpMethod, OperationBuilder, PathItem, PathsBuilder};
    use utoipa::openapi::{OpenApiBuilder, ResponsesBuilder};

    let op = OperationBuilder::new()
        .responses(ResponsesBuilder::new().build())
        .build();
    let mut doc = OpenApiBuilder::new()
        .paths(
            PathsBuilder::new()
                .path("/items/{id}", PathItem::new(HttpMethod::Post, op))
                .build(),
        )
        .build();
    document(&mut doc, &config(true).routes);
    let json = serde_json::to_value(&doc).unwrap();
    let op = &json["paths"]["/items/{id}"]["post"];
    assert_eq!(op["parameters"][0]["name"], "Idempotency-Key");
    assert_eq!(op["parameters"][0]["in"], "header");
    assert_eq!(op["parameters"][0]["required"], true);
    assert!(op["responses"]["409"].is_object());
    assert!(op["responses"]["422"].is_object());
}

#[tokio::test]
async fn a_client_that_goes_away_still_leaves_the_answer_for_its_retry() {
    let calls = Arc::new(Calls(AtomicUsize::new(0)));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (c, e, r) = (calls.clone(), entered.clone(), release.clone());
    let router = Router::new().route(
        "/items/{id}",
        post(move || {
            let (c, e, r) = (c.clone(), e.clone(), r.clone());
            async move {
                e.notify_one();
                r.notified().await;
                c.0.fetch_add(1, Ordering::SeqCst);
                StatusCode::CREATED
            }
        }),
    );
    let app = apply(
        router,
        "svc",
        Arc::new(MemoryStore::default()),
        &config(false),
    );

    let gone = tokio::spawn(send_owned(
        app.clone(),
        call(Some("\"k\""), Some("u1"), "a"),
    ));
    entered.notified().await;
    gone.abort();
    release.notify_one();
    let mut answer = send(&app, call(Some("\"k\""), Some("u1"), "a")).await;
    for _ in 0..50 {
        if answer.0 != StatusCode::CONFLICT {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        answer = send(&app, call(Some("\"k\""), Some("u1"), "a")).await;
    }
    assert_eq!(answer.0, StatusCode::CREATED);
    assert_eq!(answer.1[REPLAYED_HEADER], "true");
    assert_eq!(calls.0.load(Ordering::SeqCst), 1);
}

#[test]
fn skipped_fields_leave_the_fingerprint() {
    let a = Bytes::from_static(br#"{"email":"a@b.c","password":"one"}"#);
    let b = Bytes::from_static(br#"{"password":"two","email":"a@b.c"}"#);
    let skips = ["password".to_string()];
    assert_eq!(without_fields(&a, &skips), without_fields(&b, &skips));
    assert!(!String::from_utf8_lossy(&without_fields(&a, &skips)).contains("one"));
    let other = Bytes::from_static(br#"{"email":"x@b.c","password":"one"}"#);
    assert_ne!(without_fields(&a, &skips), without_fields(&other, &skips));
    let text = Bytes::from_static(b"not json");
    assert_eq!(without_fields(&text, &skips), text);
}

#[tokio::test]
async fn a_handler_that_panics_frees_the_key() {
    let calls = Arc::new(Calls(AtomicUsize::new(0)));
    let c = calls.clone();
    let router = Router::new().route(
        "/items/{id}",
        post(move || {
            let n = c.0.fetch_add(1, Ordering::SeqCst);
            async move {
                assert!(n > 0, "first call fails");
                StatusCode::CREATED
            }
        }),
    );
    let app = apply(
        router,
        "svc",
        Arc::new(MemoryStore::default()),
        &config(false),
    );
    let first = send(&app, call(Some("\"k\""), Some("u1"), "a")).await;
    let retry = send(&app, call(Some("\"k\""), Some("u1"), "a")).await;
    assert_eq!(first.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(retry.0, StatusCode::CREATED);
}

#[tokio::test]
async fn a_body_over_the_limit_is_413() {
    let (app, calls) = setup(false);
    let req = Request::post("/items/7")
        .header(HEADER, "\"k\"")
        .header(header::CONTENT_LENGTH, (MAX_REQUEST_BYTES + 1).to_string())
        .body(Body::from(vec![b'a'; MAX_REQUEST_BYTES + 1]))
        .unwrap();
    assert_eq!(send(&app, req).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(calls.0.load(Ordering::SeqCst), 0);
}
