//! board service.
//!
//! Runs REST (through the edge proxy) and the outbox relay that publishes
//! board events to Redis Streams. Asks user over gRPC whether an author is
//! an active member. Dependencies are assembled here, in
//! `main`, instead of a DI container.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use blueprint_core::config::EmbeddedProfiles;
use blueprint_core::http::{HttpConfig, health_routes_with};
use blueprint_core::shutdown::Shutdown;
use blueprint_core::telemetry::TelemetryConfig;
use blueprint_core::{config, telemetry};
use blueprint_db::DatabaseConfig;
use blueprint_messaging::redis_streams::{self, RedisConfig, RedisPublisher};
use board_adapters::db::SeaOrmBoardRepository;
use board_adapters::events::{EnvelopeFactory, run_relay};
use board_adapters::http::{HttpState, router};
use board_adapters::members::GrpcMemberDirectory;
use board_application::BoardService;
use sea_orm::DatabaseConnection;
use serde::Deserialize;

const PROFILES: EmbeddedProfiles = blueprint_core::embed_profiles!("../config");
const SERVICE: &str = "board";

#[derive(Debug, Deserialize)]
struct Settings {
    http: HttpConfig,
    telemetry: TelemetryConfig,
    database: DatabaseConfig,
    events: EventsConfig,
    members: MembersConfig,
}

#[derive(Debug, Deserialize)]
struct MembersConfig {
    /// gRPC address of user, for example `http://user:50051` or, on fly.io,
    /// `http://<app>.flycast:50051`.
    user_grpc_url: String,
}

#[derive(Debug, Deserialize)]
struct EventsConfig {
    redis: RedisConfig,
    /// How often the outbox relay looks for new events.
    relay_interval_ms: u64,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (profile, settings): (_, Settings) =
        config::load(&PROFILES).context("loading configuration")?;
    let telemetry = telemetry::init(SERVICE, &settings.telemetry)?;
    tracing::info!(%profile, "starting {SERVICE}");

    let result = run(settings).await;
    if let Err(e) = &result {
        tracing::error!(error = ?e, "{SERVICE} stopped with an error");
    }
    telemetry.shutdown().await;
    result
}

async fn run(settings: Settings) -> anyhow::Result<()> {
    let db = blueprint_db::connect(&settings.database)
        .await
        .context("connecting to the database")?;
    let redis = redis_streams::connect(&settings.events.redis)
        .await
        .context("connecting to Redis")?;

    let repo = SeaOrmBoardRepository::new(db.clone());
    let members = GrpcMemberDirectory::connect_lazy(&settings.members.user_grpc_url)?;
    let board = Arc::new(BoardService::new(repo.clone(), EnvelopeFactory, members));
    let publisher = RedisPublisher::new(redis, &settings.events.redis);

    let shutdown = Shutdown::on_signal();
    let http_app = router(HttpState { board })
        .merge(readiness(db))
        .layer(blueprint_core::http::trace_layer());

    let relay = tokio::spawn(run_relay(
        repo,
        publisher,
        Duration::from_millis(settings.events.relay_interval_ms),
        shutdown.clone(),
    ));
    let served = blueprint_core::http::serve(settings.http.addr, http_app, shutdown.wait()).await;
    // The relay stops on the same signal and makes a last pass.
    let _ = relay.await;
    served.context("HTTP server")
}

fn readiness(db: DatabaseConnection) -> Router {
    health_routes_with(move || {
        let db = db.clone();
        async move { db.ping().await.is_ok() }
    })
}

#[cfg(test)]
mod tests {
    use blueprint_core::config::{Profile, load_for, placeholder_secrets};

    use super::*;

    #[test]
    fn every_profile_loads_when_secrets_are_set() {
        for profile in Profile::ALL {
            load_for::<Settings>(&PROFILES, profile, Some(placeholder_secrets()))
                .unwrap_or_else(|e| panic!("{profile}: {e}"));
        }
    }

    #[test]
    fn production_profiles_require_the_database_secret() {
        let mut env = placeholder_secrets();
        env.remove("APP__DATABASE__URL");
        for profile in [Profile::K8s, Profile::Fly] {
            assert!(load_for::<Settings>(&PROFILES, profile, Some(env.clone())).is_err());
        }
    }
}
