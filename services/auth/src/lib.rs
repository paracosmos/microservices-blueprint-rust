//! Auth library: login, OAuth and token issuing. It owns no database and asks
//! user over gRPC to check credentials.
//!
//! The binary in `main.rs` runs it alone (compose, Kubernetes). On fly.io the
//! `edge-fly` binary runs it in the same process as the gateway.
//!
//! Login endpoints and the gRPC client arrive in the auth step.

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

/// Auth's own routes, without health checks. `edge-fly` merges these with
/// the gateway's routes.
pub fn routes() -> Router {
    Router::new()
}

/// Everything the standalone auth service serves.
pub fn app() -> Router {
    routes()
        .merge(health_routes())
        .layer(TraceLayer::new_for_http())
}

#[cfg(test)]
mod tests {
    use blueprint_core::config::{Profile, load_for, placeholder_secrets};

    use super::*;

    #[test]
    fn every_profile_loads() {
        for profile in Profile::ALL {
            load_for::<Settings>(&PROFILES, profile, Some(placeholder_secrets()))
                .unwrap_or_else(|e| panic!("{profile}: {e}"));
        }
    }
}
