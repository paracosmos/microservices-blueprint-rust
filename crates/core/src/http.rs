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
