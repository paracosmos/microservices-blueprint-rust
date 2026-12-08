//! HTTP server helpers shared by every service.

use std::future::Future;
use std::net::SocketAddr;

use axum::Router;
use axum::routing::get;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct HttpConfig {
    /// Listen address. `0.0.0.0` (IPv4) by default, because IPv6 can be
    /// disabled inside containers. The fly profile uses `[::]`, since fly.io
    /// private networking (6PN) is IPv6 only.
    pub addr: SocketAddr,
}

/// `/health/live` and `/health/ready`, the counterpart of the Actuator
/// health groups. Readiness checks of dependencies are added per service.
pub fn health_routes() -> Router {
    Router::new()
        .route("/health/live", get(|| async { "ok" }))
        .route("/health/ready", get(|| async { "ok" }))
}

/// Like [`health_routes`], with a readiness check (for example a database
/// ping). Not ready answers 503 so the platform stops routing traffic.
pub fn health_routes_with<F, Fut>(ready: F) -> Router
where
    F: Fn() -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = bool> + Send + 'static,
{
    Router::new()
        .route("/health/live", get(|| async { "ok" }))
        .route(
            "/health/ready",
            get(move || {
                let ready = ready.clone();
                async move {
                    if ready().await {
                        (axum::http::StatusCode::OK, "ok")
                    } else {
                        (axum::http::StatusCode::SERVICE_UNAVAILABLE, "not ready")
                    }
                }
            }),
        )
}

/// A stable name for this process instance: the fly Machine id, the pod
/// name (HOSTNAME), or a random id.
pub fn instance_name() -> String {
    std::env::var("FLY_MACHINE_ID")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| format!("local-{}", std::process::id()))
}

/// Binds `addr` and serves `app` until `shutdown` completes.
pub async fn serve(
    addr: SocketAddr,
    app: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(addr = %listener.local_addr()?, "HTTP server listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
}

/// Header the gateway sets after verifying the JWT. Services behind the
/// gateway trust it.
///
/// COMPROMISE (simplicity): trusting a header is only safe because the
/// gateway strips any client-supplied value and the services are not
/// reachable from outside. A stricter setup re-verifies a token or uses mTLS.
pub const USER_ID_HEADER: &str = "x-user-id";

/// The caller's user id, taken from [`USER_ID_HEADER`]. Rejects with 401
/// when the header is missing.
#[derive(Debug, Clone)]
pub struct AuthUser(pub String);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for AuthUser {
    type Rejection = crate::error::Problem;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        parts
            .headers
            .get(USER_ID_HEADER)
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
            .map(|v| AuthUser(v.to_string()))
            .ok_or_else(crate::error::Problem::unauthorized)
    }
}

type MakeSpan = fn(&axum::http::Request<axum::body::Body>) -> tracing::Span;

/// The layer type returned by [`trace_layer`].
pub type TraceLayer = tower_http::trace::TraceLayer<
    tower_http::classify::SharedClassifier<tower_http::classify::ServerErrorsAsFailures>,
    MakeSpan,
>;

/// Request logging and tracing for every service: one span per request,
/// joined to the caller's trace when a `traceparent` header is present.
pub fn trace_layer() -> TraceLayer {
    fn make_span(req: &axum::http::Request<axum::body::Body>) -> tracing::Span {
        let span = tracing::info_span!(
            "request",
            method = %req.method(),
            path = %req.uri().path(),
            request_id = req.headers().get("x-request-id").and_then(|v| v.to_str().ok()).unwrap_or(""),
        );
        crate::telemetry::propagation::set_parent(&span, req.headers());
        span
    }
    tower_http::trace::TraceLayer::new_for_http().make_span_with(make_span as MakeSpan)
}
