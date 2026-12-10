//! Prometheus metrics on `GET /metrics`.
//!
//! HTTP requests are the histogram `http_server_requests_seconds` with
//! Micrometer's `method`, `uri`, `status` and `outcome` labels and its values
//! for unmatched requests (`NOT_FOUND`, `REDIRECTION`, `UNKNOWN`). `uri` is the
//! route template, never the raw path, so the label set stays bounded.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{MatchedPath, Request};
use axum::http::header::CONTENT_TYPE;
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};

/// Histogram of HTTP server request durations, in seconds.
pub const HTTP_SERVER_REQUESTS: &str = "http_server_requests_seconds";

const BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// How often recorded histogram samples are folded in when nobody scrapes.
const UPKEEP: Duration = Duration::from_secs(5);

static HANDLE: OnceLock<PrometheusHandle> = OnceLock::new();

/// Installs the process-wide recorder and its upkeep task once, and returns
/// its handle. Call it inside a Tokio runtime.
pub fn install() -> PrometheusHandle {
    HANDLE
        .get_or_init(|| {
            let builder = PrometheusBuilder::new();
            let recorder = match builder
                .set_buckets_for_metric(Matcher::Full(HTTP_SERVER_REQUESTS.to_string()), BUCKETS)
            {
                Ok(b) => b,
                Err(e) => {
                    tracing::warn!(error = %e, "histogram buckets rejected; using a summary");
                    PrometheusBuilder::new()
                }
            }
            .build_recorder();
            let handle = recorder.handle();
            if let Err(e) = metrics::set_global_recorder(recorder) {
                tracing::warn!(error = %e, "another metrics recorder is installed; /metrics stays empty");
            }
            let upkeep = handle.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(UPKEEP);
                loop {
                    tick.tick().await;
                    upkeep.run_upkeep();
                }
            });
            handle
        })
        .clone()
}

/// Records every request of `app` and adds `GET /metrics`, which is not
/// recorded itself. `app` keeps its own fallback.
pub fn instrument(app: Router) -> Router {
    routes(install()).merge(app.layer(axum::middleware::from_fn(track)))
}

fn routes(handle: PrometheusHandle) -> Router {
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

async fn track(req: Request, next: Next) -> Response {
    let started = Instant::now();
    let method = method_label(req.method());
    let template = req
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_owned());
    let response = next.run(req).await.into_response();
    let status = response.status();
    metrics::histogram!(
        HTTP_SERVER_REQUESTS,
        "method" => method,
        "uri" => template.unwrap_or_else(|| unmatched_uri(status).to_owned()),
        "status" => status.as_u16().to_string(),
        "outcome" => outcome(status),
    )
    .record(started.elapsed().as_secs_f64());
    response
}

fn method_label(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::PATCH => "PATCH",
        Method::DELETE => "DELETE",
        Method::OPTIONS => "OPTIONS",
        Method::TRACE => "TRACE",
        _ => "UNKNOWN",
    }
}

fn unmatched_uri(status: StatusCode) -> &'static str {
    if status == StatusCode::NOT_FOUND {
        "NOT_FOUND"
    } else if status.is_redirection() {
        "REDIRECTION"
    } else {
        "UNKNOWN"
    }
}

fn outcome(status: StatusCode) -> &'static str {
    match status.as_u16() {
        100..=199 => "INFORMATIONAL",
        200..=299 => "SUCCESS",
        300..=399 => "REDIRECTION",
        400..=499 => "CLIENT_ERROR",
        500..=599 => "SERVER_ERROR",
        _ => "UNKNOWN",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    async fn call(app: &Router, method: &str, uri: &str) -> Response {
        app.clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn requests_are_recorded_by_template_and_unmatched_ones_keep_the_app_fallback() {
        let app = instrument(
            Router::new()
                .route("/metrics-test/{id}", get(|| async { "ok" }))
                .layer(axum::middleware::map_response(
                    crate::error::rejections_as_problems,
                )),
        );

        assert_eq!(
            call(&app, "GET", "/metrics-test/1").await.status(),
            StatusCode::OK
        );
        assert_eq!(
            call(&app, "GET", "/metrics-test/2").await.status(),
            StatusCode::OK
        );
        assert_eq!(
            call(&app, "FOO", "/metrics-test/3").await.status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
        let missing = call(&app, "GET", "/metrics-test-missing/9").await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(missing.headers()[CONTENT_TYPE], "application/problem+json");
        call(&app, "GET", "/metrics").await;

        let res = call(&app, "GET", "/metrics").await;
        assert_eq!(
            res.headers()[CONTENT_TYPE],
            "text/plain; version=0.0.4; charset=utf-8"
        );
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        for series in [
            r#"{method="GET",uri="/metrics-test/{id}",status="200",outcome="SUCCESS"} 2"#,
            r#"{method="UNKNOWN",uri="/metrics-test/{id}",status="405",outcome="CLIENT_ERROR"} 1"#,
            r#"{method="GET",uri="NOT_FOUND",status="404",outcome="CLIENT_ERROR"} 1"#,
        ] {
            assert!(
                text.contains(&format!("{HTTP_SERVER_REQUESTS}_count{series}")),
                "{series}\n{text}"
            );
        }
        assert!(
            !text.contains("/metrics-test/1"),
            "raw paths stay out of the labels"
        );
        assert!(
            !text.contains(r#"uri="/metrics""#),
            "scrapes are not recorded"
        );
    }
}
