//! user service.
//!
//! Serves REST (through the gateway) and gRPC (called by auth) from one
//! process. Dependencies are assembled here, in `main`, instead of a DI
//! container.

use std::net::SocketAddr;

use anyhow::Context;
use axum::Router;
use blueprint_core::config::EmbeddedProfiles;
use blueprint_core::http::{HttpConfig, health_routes};
use blueprint_core::shutdown::Shutdown;
use blueprint_core::telemetry::TelemetryConfig;
use blueprint_core::{config, telemetry};
use blueprint_db::DatabaseConfig;
use serde::Deserialize;
use tower_http::trace::TraceLayer;

const PROFILES: EmbeddedProfiles = blueprint_core::embed_profiles!("../config");

#[derive(Debug, Deserialize)]
struct Settings {
    http: HttpConfig,
    grpc: GrpcConfig,
    telemetry: TelemetryConfig,
    database: DatabaseConfig,
}

#[derive(Debug, Deserialize)]
struct GrpcConfig {
    addr: SocketAddr,
}

fn http_app() -> Router {
    health_routes().layer(TraceLayer::new_for_http())
}

async fn serve_grpc(addr: SocketAddr, shutdown: Shutdown) -> anyhow::Result<()> {
    // Standard gRPC health service (grpc.health.v1.Health). Kubernetes probes,
    // grpcurl and the Flycast PoC use it. UserAuthService is added in the
    // user step.
    let (_reporter, health) = tonic_health::server::health_reporter();

    tracing::info!(%addr, "gRPC server listening");
    tonic::transport::Server::builder()
        .add_service(health)
        .serve_with_shutdown(addr, shutdown.wait())
        .await?;
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (profile, settings): (_, Settings) =
        config::load(&PROFILES).context("loading configuration")?;
    let telemetry = telemetry::init("user", &settings.telemetry)?;
    tracing::info!(%profile, database = ?settings.database, "starting user");

    let shutdown = Shutdown::on_signal();
    let result = tokio::try_join!(
        async {
            blueprint_core::http::serve(settings.http.addr, http_app(), shutdown.clone().wait())
                .await
                .context("HTTP server")
        },
        serve_grpc(settings.grpc.addr, shutdown.clone()),
    );
    telemetry.shutdown().await;
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use blueprint_core::config::{Profile, load_for, placeholder_secrets};

    use super::*;

    #[test]
    fn every_profile_loads_when_secrets_are_set() {
        let secrets = placeholder_secrets();
        for profile in Profile::ALL {
            load_for::<Settings>(&PROFILES, profile, Some(secrets.clone()))
                .unwrap_or_else(|e| panic!("{profile}: {e}"));
        }
    }

    fn without_db() -> HashMap<String, String> {
        let mut env = placeholder_secrets();
        env.remove("APP__DATABASE__URL");
        env
    }

    #[test]
    fn production_profiles_require_the_database_secret() {
        for profile in [Profile::K8s, Profile::Fly] {
            assert!(load_for::<Settings>(&PROFILES, profile, Some(without_db())).is_err());
        }
    }
}
