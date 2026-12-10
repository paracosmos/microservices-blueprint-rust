//! Prometheus metrics on `GET /metrics`, the counterpart of Actuator's
//! `/actuator/prometheus`.
//!
//! HTTP requests are recorded as `http_server_requests_seconds` with the
//! labels Micrometer uses (`method`, `uri`, `status`), so one dashboard reads
//! both runtimes. `uri` is the route template, never the raw path, to keep the
//! label set bounded. The edge does not route `/metrics`: only scrapers inside
//! the private network reach it.

use std::sync::OnceLock;
use std::time::Instant;

use axum::Router;
use axum::extract::{MatchedPath, Request};
use axum::http::header::CONTENT_TYPE;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};

/// Histogram of HTTP server request durations, in seconds.
pub const HTTP_REQUESTS: &str = "http_server_requests_seconds";

const BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

static HANDLE: OnceLock<PrometheusHandle> = OnceLock::new();

/// Installs the process-wide recorder once and returns its handle.
pub fn install() -> PrometheusHandle {
    HANDLE
        .get_or_init(|| {
            // Errors only for empty buckets; a summary is the fallback.
            let recorder = PrometheusBuilder::new()
                .set_buckets_for_metric(Matcher::Full(HTTP_REQUESTS.to_string()), BUCKETS)
                .unwrap_or_else(|_| PrometheusBuilder::new())
                .build_recorder();
            let handle = recorder.handle();
            // Fails only when another recorder is already set (tests); the handle still renders.
            let _ = metrics::set_global_recorder(recorder);
            handle
        })
        .clone()
}

/// `GET /metrics` in the Prometheus text format.
pub fn routes(handle: PrometheusHandle) -> Router {
    Router::new().route(
        "/metrics",
        get(move || {
            let handle = handle.clone();
            async move {
                (
                    [(CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
                    handle.render(),
                )
            }
        }),
    )
}

/// Middleware that records every request in [`HTTP_REQUESTS`]. Apply with
/// `axum::middleware::from_fn(metrics::track)`.
pub async fn track(req: Request, next: Next) -> Response {
    let started = Instant::now();
    let method = req.method().as_str().to_owned();
    let uri = req
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| "UNKNOWN".to_owned(), |p| p.as_str().to_owned());
    let response = next.run(req).await.into_response();
    metrics::histogram!(
        HTTP_REQUESTS,
        "method" => method,
        "uri" => uri,
        "status" => response.status().as_u16().to_string(),
    )
    .record(started.elapsed().as_secs_f64());
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::StatusCode;
    use tower::ServiceExt;

    #[tokio::test]
    async fn requests_are_counted_by_route_template_and_rendered() {
        let handle = install();
        let app = Router::new()
            .route("/items/{id}", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(track))
            .merge(routes(handle));

        let call = |uri: &str| {
            app.clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        };
        assert_eq!(call("/items/1").await.unwrap().status(), StatusCode::OK);
        assert_eq!(call("/items/2").await.unwrap().status(), StatusCode::OK);

        let res = call("/metrics").await.unwrap();
        assert_eq!(
            res.headers()[CONTENT_TYPE],
            "text/plain; version=0.0.4; charset=utf-8"
        );
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            text.contains(r#"http_server_requests_seconds_count{method="GET",uri="/items/{id}",status="200"} 2"#),
            "{text}"
        );
        assert!(
            !text.contains("/items/1"),
            "raw paths stay out of the labels"
        );
    }
}
