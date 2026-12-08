//! Gateway library.
//!
//! The binary in `main.rs` runs it alone (compose, Kubernetes). On fly.io the
//! `edge-fly` binary runs it in the same process as auth. This crate never
//! depends on the auth crate; the compiler keeps that boundary.
//!
//! Routing, JWT verification and header sanitizing arrive in the gateway step.

use axum::Router;
use blueprint_core::config::EmbeddedProfiles;
use blueprint_core::http::{HttpConfig, health_routes};
use blueprint_core::telemetry::TelemetryConfig;
use serde::Deserialize;
use tower_http::trace::TraceLayer;

pub const PROFILES: EmbeddedProfiles = blueprint_core::embed_profiles!("config");

#[derive(Debug, Clone, Deserialize)]
pub struct Settings {
    pub http: HttpConfig,
    pub telemetry: TelemetryConfig,
}

/// The gateway's own routes, without health checks. `edge-fly` merges these
/// with auth's routes.
pub fn routes() -> Router {
    Router::new()
}

/// Everything the standalone gateway serves.
pub fn app() -> Router {
    routes()
        .merge(health_routes())
        .layer(TraceLayer::new_for_http())
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use blueprint_core::config::{Profile, load_for, placeholder_secrets};
    use tower::ServiceExt;

    use super::*;

    #[test]
    fn every_profile_loads() {
        for profile in Profile::ALL {
            load_for::<Settings>(&PROFILES, profile, Some(placeholder_secrets()))
                .unwrap_or_else(|e| panic!("{profile}: {e}"));
        }
    }

    #[tokio::test]
    async fn liveness_is_ok() {
        let res = app()
            .oneshot(Request::get("/health/live").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }
}
