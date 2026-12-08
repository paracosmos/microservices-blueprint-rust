//! fly.io assembly binary.
//!
//! COMPROMISE (cost): the fly.io free plan allows three machines, so gateway
//! and auth share one process there. The code stays in two crates and only
//! this binary links them together. Compose and Kubernetes run them as two
//! services, which is the reference setup. See the plan's decision table.

use anyhow::Context;
use axum::Router;
use blueprint_core::config::EmbeddedProfiles;
use blueprint_core::http::{HttpConfig, health_routes};
use blueprint_core::telemetry::TelemetryConfig;
use blueprint_core::{config, shutdown, telemetry};
use serde::Deserialize;
use tower_http::trace::TraceLayer;

const PROFILES: EmbeddedProfiles = blueprint_core::embed_profiles!("config");

#[derive(Debug, Deserialize)]
struct Settings {
    http: HttpConfig,
    telemetry: TelemetryConfig,
}

fn app() -> Router {
    gateway::routes()
        .merge(auth::routes())
        .merge(health_routes())
        .layer(TraceLayer::new_for_http())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (profile, settings): (_, Settings) =
        config::load(&PROFILES).context("loading configuration")?;
    let telemetry = telemetry::init("edge-fly", &settings.telemetry)?;
    tracing::info!(%profile, "starting edge-fly (gateway + auth)");

    let result = blueprint_core::http::serve(settings.http.addr, app(), shutdown::signal()).await;
    telemetry.shutdown().await;
    Ok(result?)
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

    #[test]
    fn gateway_and_auth_routes_do_not_overlap() {
        // axum panics on duplicate routes when merging.
        let _ = app();
    }
}
