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
use blueprint_core::telemetry::LogConfig;
use blueprint_core::{config, shutdown, telemetry};
use serde::Deserialize;
use tower_http::trace::TraceLayer;

const PROFILES: EmbeddedProfiles = blueprint_core::embed_profiles!("config");

#[derive(Debug, Deserialize)]
struct Settings {
    http: HttpConfig,
    log: LogConfig,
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
    telemetry::init(&settings.log)?;
    tracing::info!(%profile, "starting edge-fly (gateway + auth)");

    blueprint_core::http::serve(settings.http.addr, app(), shutdown::signal()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use blueprint_core::config::{Profile, load_for};

    use super::*;

    #[test]
    fn every_profile_loads() {
        for profile in Profile::ALL {
            load_for::<Settings>(&PROFILES, profile, Some(Default::default()))
                .unwrap_or_else(|e| panic!("{profile}: {e}"));
        }
    }

    #[test]
    fn gateway_and_auth_routes_do_not_overlap() {
        // axum panics on duplicate routes when merging.
        let _ = app();
    }
}
