//! fly.io assembly binary.
//!
//! COMPROMISE (cost): the fly.io free plan allows three machines, so gateway
//! and auth share one process there. The code stays in two crates and only
//! this binary links them: auth's routes are handed to the gateway as local
//! routes and pass through the same middleware. Compose and Kubernetes run
//! gateway and auth as two services, which is the reference setup.

use anyhow::Context;
use axum::Router;
use blueprint_core::config::EmbeddedProfiles;
use blueprint_core::http::{HttpConfig, health_routes};
use blueprint_core::telemetry::TelemetryConfig;
use blueprint_core::{config, shutdown, telemetry};
use serde::Deserialize;

const PROFILES: EmbeddedProfiles = blueprint_core::embed_profiles!("config");

#[derive(Debug, Deserialize)]
struct Settings {
    http: HttpConfig,
    telemetry: TelemetryConfig,
    gateway: gateway::GatewayConfig,
    auth: auth::AuthConfig,
}

fn app(settings: &Settings) -> anyhow::Result<Router> {
    anyhow::ensure!(
        settings.gateway.upstreams.auth.is_none(),
        "gateway.upstreams.auth must be unset: auth runs in this process"
    );
    let auth_routes = auth::routes_from_config(&settings.auth)?;
    Ok(gateway::app(&settings.gateway, auth_routes)?
        .merge(health_routes())
        .layer(blueprint_core::http::trace_layer()))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (profile, settings): (_, Settings) =
        config::load(&PROFILES).context("loading configuration")?;
    let telemetry = telemetry::init("edge", &settings.telemetry)?;
    tracing::info!(%profile, "starting edge-fly (gateway + auth)");

    let result = async {
        blueprint_core::http::serve(settings.http.addr, app(&settings)?, shutdown::signal())
            .await?;
        anyhow::Ok(())
    }
    .await;
    telemetry.shutdown().await;
    result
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
