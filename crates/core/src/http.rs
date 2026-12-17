//! HTTP server helpers shared by every service.

use std::collections::BTreeSet;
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
    /// Serves the OpenAPI document and Swagger UI ([`api_docs`]). On only in
    /// the local profile: the API surface is not published in production.
    #[serde(default)]
    pub api_docs: bool,
}

/// The OpenAPI document at `/v3/api-docs` and Swagger UI at `/swagger-ui/`,
/// the paths springdoc uses, when `enabled`; otherwise no routes.
/// `doc` is built only when enabled.
pub fn api_docs(enabled: bool, doc: impl FnOnce() -> utoipa::openapi::OpenApi) -> Router {
    if !enabled {
        return Router::new();
    }
    utoipa_swagger_ui::SwaggerUi::new("/swagger-ui")
        .url("/v3/api-docs", doc())
        .into()
}

/// For tests: fails when the paths routed in `sources` (`.route("...")`
/// literals and `&str` constants outside `#[cfg(test)]`, less `unrouted`) differ
/// from the paths of `doc`, or when two operations share an id.
pub fn check_api_doc(
    doc: &utoipa::openapi::OpenApi,
    sources: &[&str],
    unrouted: &[&str],
) -> Result<(), String> {
    let routed: BTreeSet<String> = sources
        .iter()
        .flat_map(|src| routed_paths(src))
        .filter(|p| !unrouted.contains(&p.as_str()))
        .collect();
    let documented: BTreeSet<String> = doc.paths.paths.keys().cloned().collect();
    if documented != routed {
        return Err(format!(
            "documented but not routed: {:?}; routed but not documented: {:?}",
            documented.difference(&routed).collect::<Vec<_>>(),
            routed.difference(&documented).collect::<Vec<_>>()
        ));
    }
    let mut ids = BTreeSet::new();
    match operation_ids(doc).find(|id| !ids.insert(id.clone())) {
        Some(id) => Err(format!("duplicate operation id {id}")),
        None => Ok(()),
    }
}

/// Set to write the document files instead of comparing them.
pub const UPDATE_OPENAPI_ENV: &str = "UPDATE_OPENAPI";

/// For tests: fails when `path` (the committed `openapi/<service>.json`)
/// differs from `doc`. Writes the file when it is missing or when
/// [`UPDATE_OPENAPI_ENV`] is set; CI fails on a file left uncommitted.
pub fn check_openapi_file(
    doc: &utoipa::openapi::OpenApi,
    path: &std::path::Path,
) -> Result<(), String> {
    let json = doc.to_pretty_json().map_err(|e| e.to_string())? + "\n";
    let committed = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if committed.as_deref() == Some(json.as_str()) {
        return Ok(());
    }
    if committed.is_none() || std::env::var_os(UPDATE_OPENAPI_ENV).is_some() {
        return std::fs::write(path, json).map_err(|e| format!("{}: {e}", path.display()));
    }
    Err(format!(
        "{} is not the document the code builds: run scripts/openapi-export.sh and commit it",
        path.display()
    ))
}

/// `.route("...")` literals and `&str` constants that start with `/`.
fn routed_paths(src: &str) -> Vec<String> {
    let code = src.split("#[cfg(test)]").next().unwrap_or_default();
    [".route(", "&str = "]
        .into_iter()
        .flat_map(|marker| code.split(marker).skip(1))
        .filter_map(|part| part.trim_start().strip_prefix('"')?.split('"').next())
        .filter(|lit| lit.starts_with('/'))
        .map(str::to_string)
        .collect()
}

fn operation_ids(doc: &utoipa::openapi::OpenApi) -> impl Iterator<Item = String> + '_ {
    doc.paths.paths.values().flat_map(|item| {
        [
            &item.get,
            &item.put,
            &item.post,
            &item.delete,
            &item.options,
            &item.head,
            &item.patch,
            &item.trace,
        ]
        .into_iter()
        .flatten()
        .map(|op| op.operation_id.clone().unwrap_or_default())
    })
}

/// The bearer token scheme every protected operation names (`bearer`).
pub struct BearerAuth;

impl utoipa::Modify for BearerAuth {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
        openapi
            .components
            .get_or_insert_default()
            .add_security_scheme(
                "bearer",
                SecurityScheme::Http(
                    HttpBuilder::new()
                        .scheme(HttpAuthScheme::Bearer)
                        .bearer_format("JWT")
                        .build(),
                ),
            );
    }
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

/// Header the edge proxy (Envoy) sets after verifying the JWT. Services
/// behind it trust it.
///
/// COMPROMISE (simplicity): trusting a header is only safe because the proxy
/// strips any client-supplied value before verifying, and the services are
/// not reachable from outside (fly private network, Kubernetes
/// NetworkPolicy). A stricter setup re-verifies the token or uses mTLS.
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

/// Header the edge proxy sets from the token's `role` claim, under the same
/// trust as [`USER_ID_HEADER`]. Absent for a member without a role.
pub const USER_ROLE_HEADER: &str = "x-user-role";

/// Role value of an administrator.
pub const ADMIN_ROLE: &str = "admin";

/// An administrator: 401 without a user, 403 unless [`USER_ROLE_HEADER`] is `admin`.
/// The role comes from the token, so a revoked admin keeps it until the token expires.
#[derive(Debug, Clone)]
pub struct AdminUser(pub String);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for AdminUser {
    type Rejection = crate::error::Problem;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let AuthUser(id) = AuthUser::from_request_parts(parts, state).await?;
        let role = parts
            .headers
            .get(USER_ROLE_HEADER)
            .and_then(|v| v.to_str().ok());
        if role == Some(ADMIN_ROLE) {
            Ok(AdminUser(id))
        } else {
            tracing::warn!(user_id = %id, path = %parts.uri.path(), "admin route refused");
            Err(crate::error::Problem::new(
                axum::http::StatusCode::FORBIDDEN,
                None,
            ))
        }
    }
}

type MakeSpan<B> = fn(&axum::http::Request<B>) -> tracing::Span;

/// The layer type returned by [`trace_layer`].
pub type TraceLayer<B = axum::body::Body> = tower_http::trace::TraceLayer<
    tower_http::classify::SharedClassifier<tower_http::classify::ServerErrorsAsFailures>,
    MakeSpan<B>,
>;

/// Request logging and tracing for every service: one span per request,
/// joined to the caller's trace when a `traceparent` header is present.
/// The span records `trace_id` and `span_id`, so JSON log lines written
/// inside it can be matched to the trace.
pub fn trace_layer() -> TraceLayer {
    tower_http::trace::TraceLayer::new_for_http()
        .make_span_with(make_span::<axum::body::Body> as MakeSpan<axum::body::Body>)
}

fn make_span<B>(req: &axum::http::Request<B>) -> tracing::Span {
    let span = tracing::info_span!(
        "request",
        method = %req.method(),
        path = %req.uri().path(),
        request_id = req.headers().get("x-request-id").and_then(|v| v.to_str().ok()).unwrap_or(""),
        trace_id = tracing::field::Empty,
        span_id = tracing::field::Empty,
    );
    crate::telemetry::propagation::set_parent(&span, req.headers());
    crate::telemetry::propagation::record_ids(&span);
    span
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use super::*;
    use crate::shutdown::Shutdown;

    async fn status(app: Router, uri: &str, header: Option<(&str, &str)>) -> StatusCode {
        let mut req = Request::get(uri);
        if let Some((k, v)) = header {
            req = req.header(k, v);
        }
        app.oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn health_routes_answer_ok() {
        assert_eq!(
            status(health_routes(), "/health/live", None).await,
            StatusCode::OK
        );
        assert_eq!(
            status(health_routes(), "/health/ready", None).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn readiness_reflects_the_check() {
        let up = health_routes_with(|| async { true });
        let down = health_routes_with(|| async { false });
        assert_eq!(status(up, "/health/ready", None).await, StatusCode::OK);
        assert_eq!(
            status(down.clone(), "/health/ready", None).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        // Liveness does not depend on dependencies.
        assert_eq!(status(down, "/health/live", None).await, StatusCode::OK);
    }

    fn whoami() -> Router {
        Router::new().route("/me", get(|AuthUser(id): AuthUser| async move { id }))
    }

    #[tokio::test]
    async fn auth_user_requires_the_header() {
        assert_eq!(
            status(whoami(), "/me", None).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status(whoami(), "/me", Some((USER_ID_HEADER, ""))).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status(whoami(), "/me", Some((USER_ID_HEADER, "u-1"))).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn admin_user_needs_the_admin_role() {
        let app = Router::new().route("/admin", get(|AdminUser(id): AdminUser| async move { id }));
        let call = |headers: &[(&str, &str)]| {
            let mut req = axum::http::Request::builder().uri("/admin");
            for (k, v) in headers {
                req = req.header(*k, *v);
            }
            let app = app.clone();
            let req = req.body(axum::body::Body::empty()).unwrap();
            async move { app.oneshot(req).await.unwrap().status() }
        };
        assert_eq!(call(&[]).await, StatusCode::UNAUTHORIZED);
        assert_eq!(
            call(&[(USER_ROLE_HEADER, "admin")]).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(&[(USER_ID_HEADER, "u-1")]).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(&[(USER_ID_HEADER, "u-1"), (USER_ROLE_HEADER, "Admin")]).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(&[(USER_ID_HEADER, "u-1"), (USER_ROLE_HEADER, "admin")]).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn trace_layer_wraps_requests() {
        let app = health_routes().layer(trace_layer());
        assert_eq!(
            status(app, "/health/live", Some(("x-request-id", "r-1"))).await,
            StatusCode::OK
        );
    }

    #[test]
    fn incoming_traceparent_becomes_the_parent_and_its_ids_are_recorded() {
        use opentelemetry::trace::{TraceContextExt, TracerProvider as _};
        use tracing_opentelemetry::OpenTelemetrySpanExt;
        use tracing_subscriber::layer::SubscriberExt;

        opentelemetry::global::set_text_map_propagator(
            opentelemetry_sdk::propagation::TraceContextPropagator::new(),
        );
        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder().build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));

        tracing::subscriber::with_default(subscriber, || {
            let req = Request::get("/x")
                .header(
                    "traceparent",
                    "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                )
                .body(Body::empty())
                .unwrap();
            let span = make_span(&req);
            let cx = span.context();
            assert_eq!(
                cx.span().span_context().trace_id().to_string(),
                "4bf92f3577b34da6a3ce929d0e0e4736"
            );
        });
    }

    #[tokio::test]
    async fn serve_stops_on_shutdown() {
        let (tx, shutdown) = Shutdown::manual();
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let server = tokio::spawn(serve(addr, health_routes(), shutdown.wait()));
        tx.send(true).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .expect("server should stop")
            .unwrap()
            .unwrap();
    }

    #[test]
    fn instance_name_is_never_empty() {
        assert!(!instance_name().is_empty());
    }
}

#[cfg(test)]
mod api_doc_tests {
    use utoipa::openapi::path::{HttpMethod, OperationBuilder, PathItem, PathsBuilder};
    use utoipa::openapi::{OpenApi, OpenApiBuilder};

    use super::*;

    fn doc(ops: &[(&str, &str)]) -> OpenApi {
        let mut paths = PathsBuilder::new();
        for (path, id) in ops {
            let op = OperationBuilder::new().operation_id(Some(*id)).build();
            paths = paths.path(*path, PathItem::new(HttpMethod::Get, op));
        }
        OpenApiBuilder::new().paths(paths.build()).build()
    }

    const SRC: &str = r#"
        const FILE: &str = "/b";
        fn r() { Router::new().route("/a", get(a)).route(
            "/off", any(off)) }
        #[cfg(test)]
        mod tests { fn t() { app.route("/test-only", get(t)); } }
    "#;

    #[test]
    fn matching_paths_and_unique_ids_pass() {
        assert_eq!(
            check_api_doc(&doc(&[("/a", "a"), ("/b", "b")]), &[SRC], &["/off"]),
            Ok(())
        );
    }

    #[test]
    fn a_routed_path_missing_from_the_doc_fails() {
        let err = check_api_doc(&doc(&[("/a", "a")]), &[SRC], &["/off"]).unwrap_err();
        assert!(err.contains("\"/b\""), "{err}");
    }

    #[test]
    fn a_duplicate_operation_id_fails() {
        let err = check_api_doc(&doc(&[("/a", "x"), ("/b", "x")]), &[SRC], &["/off"]).unwrap_err();
        assert!(err.contains("duplicate operation id x"), "{err}");
    }

    #[test]
    fn the_openapi_file_is_written_when_missing_and_compared_after() {
        let dir = std::env::temp_dir().join(format!("openapi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("svc.json");
        let _ = std::fs::remove_file(&path);
        let a = doc(&[("/a", "a")]);
        assert_eq!(check_openapi_file(&a, &path), Ok(()));
        assert_eq!(check_openapi_file(&a, &path), Ok(()));
        let err = check_openapi_file(&doc(&[("/b", "b")]), &path).unwrap_err();
        assert!(err.contains("openapi-export"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn api_docs_are_absent_when_off() {
        let _ = api_docs(false, || panic!("built while off"));
    }
}
