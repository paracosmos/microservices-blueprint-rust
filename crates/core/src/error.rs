//! HTTP error responses in the RFC 9457 "problem details" format, the
//! counterpart of Spring's `ProblemDetail`.

use std::time::Duration;

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct Problem {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub title: &'static str,
    pub status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl Problem {
    pub fn new(status: StatusCode, detail: impl Into<Option<String>>) -> Self {
        Self {
            kind: "about:blank",
            title: status.canonical_reason().unwrap_or("Error"),
            status: status.as_u16(),
            detail: detail.into(),
        }
    }

    pub fn bad_request(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, Some(detail.into()))
    }
    pub fn unauthorized() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, None)
    }
    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, None)
    }
    pub fn conflict(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, Some(detail.into()))
    }
    /// Logs the cause and hides it from the client.
    pub fn internal(cause: impl std::fmt::Display) -> Self {
        tracing::error!(error = %cause, "internal error");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, None)
    }
}

/// Turns the plain-text 4xx answers axum gives on its own (a bad JSON body,
/// query or path, an unknown route or method) into problem details, so
/// every error a client sees has the same shape. Other headers, such as
/// `Allow` on a 405, are kept. Use with `axum::middleware::map_response`.
pub async fn rejections_as_problems(res: Response) -> Response {
    let plain = res
        .headers()
        .get(header::CONTENT_TYPE)
        .is_none_or(|v| v.as_bytes().starts_with(b"text/plain"));
    if !res.status().is_client_error() || !plain {
        return res;
    }
    let (mut parts, body) = res.into_parts();
    let detail = axum::body::to_bytes(body, 4096)
        .await
        .ok()
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .filter(|d| !d.is_empty());
    let mut problem = Problem::new(parts.status, detail).into_response();
    parts.headers.remove(header::CONTENT_TYPE);
    parts.headers.remove(header::CONTENT_LENGTH);
    let headers = problem.headers_mut();
    for (name, value) in &parts.headers {
        headers.append(name.clone(), value.clone());
    }
    problem
}

/// Adds `Retry-After`, in whole seconds rounded up (at least 1), to a 503;
/// other statuses and a `None` hint are answered as they are.
pub fn with_retry_after(problem: Problem, hint: Option<Duration>) -> Response {
    let unavailable = problem.status == StatusCode::SERVICE_UNAVAILABLE.as_u16();
    let mut res = problem.into_response();
    if let Some(left) = hint.filter(|_| unavailable) {
        let secs = left.as_millis().div_ceil(1000).max(1);
        res.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(secs as u64));
    }
    res
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (
            status,
            [(header::CONTENT_TYPE, "application/problem+json")],
            Json(self),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use axum::routing::post;
    use tower::ServiceExt;

    use super::*;

    #[derive(serde::Deserialize)]
    struct In {
        #[allow(dead_code)]
        n: u32,
    }

    fn app() -> Router {
        Router::new()
            .route("/", post(|Json(_): Json<In>| async { "ok" }))
            .route("/conflict", post(|| async { Problem::conflict("taken") }))
            .layer(axum::middleware::map_response(rejections_as_problems))
    }

    async fn call(req: Request<Body>) -> (StatusCode, String, serde_json::Value) {
        let res = app().oneshot(req).await.unwrap();
        let status = res.status();
        let ct = res.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .to_string();
        let body = to_bytes(res.into_body(), 1 << 16).await.unwrap();
        (
            status,
            ct,
            serde_json::from_slice(&body).unwrap_or_default(),
        )
    }

    #[tokio::test]
    async fn framework_rejections_become_problem_details() {
        let bad_json = Request::post("/")
            .header("content-type", "application/json")
            .body(Body::from("{"))
            .unwrap();
        let (status, ct, body) = call(bad_json).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(ct, "application/problem+json");
        assert_eq!(body["status"], 400);
        assert!(body["detail"].is_string());

        let no_route = Request::get("/nowhere").body(Body::empty()).unwrap();
        let (status, ct, body) = call(no_route).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(ct, "application/problem+json");
        assert_eq!(body["title"], "Not Found");
    }

    #[tokio::test]
    async fn a_wrong_method_keeps_its_allow_header() {
        let res = app()
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(
            res.headers()[header::CONTENT_TYPE],
            "application/problem+json"
        );
        assert!(
            res.headers()[header::ALLOW]
                .to_str()
                .unwrap()
                .contains("POST")
        );
    }

    #[tokio::test]
    async fn problems_pass_through_unchanged() {
        let req = Request::post("/conflict").body(Body::empty()).unwrap();
        let (status, _, body) = call(req).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["detail"], "taken");
    }

    #[test]
    fn retry_after_rounds_up_and_only_on_503() {
        let busy = Problem::new(StatusCode::SERVICE_UNAVAILABLE, None);
        let res = with_retry_after(busy.clone(), Some(Duration::from_millis(1200)));
        assert_eq!(res.headers()[header::RETRY_AFTER], "2");
        let res = with_retry_after(busy.clone(), Some(Duration::ZERO));
        assert_eq!(res.headers()[header::RETRY_AFTER], "1");
        assert!(
            !with_retry_after(busy, None)
                .headers()
                .contains_key(header::RETRY_AFTER)
        );
        let res = with_retry_after(Problem::not_found(), Some(Duration::from_secs(1)));
        assert!(!res.headers().contains_key(header::RETRY_AFTER));
    }
}
