//! board service.
//!
//! Runs REST (through the edge proxy), the outbox relay that publishes
//! board events to the broker (RabbitMQ, or Redis Streams), and the consumer
//! of user's member events that keeps the author copy (read model). Refuses writes
//! from members user revoked (the list in Redis). Dependencies are assembled
//! here, in `main`, instead of a DI container.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use blueprint_core::config::EmbeddedProfiles;
use blueprint_core::http::BearerAuth;
use blueprint_core::http::{HttpConfig, health_routes_with, instance_name};
use blueprint_core::shutdown::Shutdown;
use blueprint_core::telemetry::TelemetryConfig;
use blueprint_core::{config, telemetry};
use blueprint_db::outbox::SeaOrmOutbox;
use blueprint_db::{DatabaseConfig, Target};
use blueprint_messaging::amqp::AmqpConfig;
use blueprint_messaging::outbox::{RelaySchedule, run_relay};
use blueprint_messaging::redis_streams::{self, RedisConfig};
use blueprint_messaging::{Provider, Publisher, Subscription, streams};
use board_adapters::authors_db::SeaOrmAuthorProfiles;
use board_adapters::db::SeaOrmBoardRepository;
use board_adapters::events::{EnvelopeFactory, MemberEventHandler};
use board_adapters::files_db::SeaOrmFileRepository;
use board_adapters::files_http::{self, FileState, run_sweep};
use board_adapters::http::{HttpState, router};
use board_adapters::members::RedisMemberAccess;
use board_adapters::storage::StorageConfig;
use board_application::BoardService;
use board_application::authors::AuthorService;
use board_application::files::FileService;
use sea_orm::DatabaseConnection;
use serde::Deserialize;

const PROFILES: EmbeddedProfiles = blueprint_core::embed_profiles!("../config");
const SERVICE: &str = "board";
const CONSUMER_GROUP: &str = "board-service";

#[derive(Debug, Deserialize)]
struct Settings {
    http: HttpConfig,
    telemetry: TelemetryConfig,
    database: DatabaseConfig,
    events: EventsConfig,
    storage: StorageConfig,
}

/// How often unconfirmed uploads are looked for.
const SWEEP_EVERY: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Deserialize)]
struct EventsConfig {
    #[serde(default)]
    provider: Provider,
    /// Its url is required with provider `rabbitmq`.
    #[serde(default)]
    amqp: AmqpConfig,
    /// Always required: the revocation list lives here; with provider `redis`
    /// the events too.
    redis: RedisConfig,
    /// How often the outbox relay looks for new events.
    relay_interval_ms: u64,
    /// Published outbox rows are deleted after this many days.
    outbox_retention_days: u64,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (profile, settings): (_, Settings) =
        config::load(&PROFILES).context("loading configuration")?;
    let telemetry = telemetry::init(SERVICE, &settings.telemetry)?;
    tracing::info!(%profile, "starting {SERVICE}");

    let result = run(profile, settings).await;
    if let Err(e) = &result {
        tracing::error!(error = ?e, "{SERVICE} stopped with an error");
    }
    telemetry.shutdown().await;
    result
}

async fn run(profile: config::Profile, settings: Settings) -> anyhow::Result<()> {
    // Checked before anything connects, so a missing storage key fails fast.
    let storage = if settings.storage.enabled {
        Some(settings.storage.build()?)
    } else {
        None
    };
    let db = open_database(profile, &settings.database).await?;
    let redis = redis_streams::connect(&settings.events.redis)
        .await
        .context("connecting to Redis")?;
    let events = &settings.events;
    let publisher = Publisher::for_provider(
        events.provider,
        &events.amqp,
        &redis,
        &events.redis,
        SERVICE,
    )
    .map_err(anyhow::Error::msg)?;

    let repo = SeaOrmBoardRepository::new(db.clone());
    let board = Arc::new(BoardService::new(
        repo,
        EnvelopeFactory,
        RedisMemberAccess::new(redis),
    ));

    let shutdown = Shutdown::on_signal();
    let (file_routes, sweep) = match storage {
        Some(storage) => {
            let files = Arc::new(FileService::new(
                SeaOrmFileRepository::new(db.clone()),
                storage,
            ));
            let sweep = tokio::spawn(run_sweep(files.clone(), SWEEP_EVERY, shutdown.clone()));
            (files_http::router(FileState { files }), Some(sweep))
        }
        None => (files_http::disabled_router(), None),
    };
    let authors = Arc::new(AuthorService::new(SeaOrmAuthorProfiles::new(db.clone())));
    let app = router(HttpState {
        board,
        authors: authors.clone(),
    })
    .merge(file_routes)
    .merge(blueprint_core::http::api_docs(
        settings.http.api_docs,
        api_doc,
    ))
    .merge(readiness(db.clone()))
    .layer(axum::middleware::map_response(
        blueprint_core::error::rejections_as_problems,
    ));
    let http_app =
        blueprint_core::metrics::instrument(app).layer(blueprint_core::http::trace_layer());

    let relay = tokio::spawn(run_relay(
        SeaOrmOutbox::new(db),
        publisher,
        streams::BOARD_EVENTS,
        RelaySchedule::from_settings(
            settings.events.relay_interval_ms,
            settings.events.outbox_retention_days,
        ),
        shutdown.clone(),
    ));
    let sub = Subscription {
        stream: streams::USER_EVENTS,
        group: CONSUMER_GROUP,
        consumer: instance_name(),
    };
    // An error ends the process at once; the spawned tasks end with it.
    tokio::try_join!(
        async {
            blueprint_core::http::serve(settings.http.addr, http_app, shutdown.clone().wait())
                .await
                .context("HTTP server")
        },
        async {
            blueprint_messaging::consume(
                settings.events.provider,
                &settings.events.amqp,
                &settings.events.redis,
                sub,
                MemberEventHandler::new(authors),
                shutdown.clone(),
            )
            .await
            .map_err(anyhow::Error::msg)
        },
    )?;
    // The relay stops on the same signal and makes a last pass.
    let _ = relay.await;
    if let Some(sweep) = sweep {
        let _ = sweep.await;
    }
    Ok(())
}

/// Opens `database.url`, or in the local profile only, the SQLite fallback
/// file when no URL is set.
async fn open_database(
    profile: config::Profile,
    cfg: &DatabaseConfig,
) -> anyhow::Result<DatabaseConnection> {
    let target = cfg.target(profile).context("database settings")?;
    if let Target::SqliteFallback(path) = &target {
        tracing::warn!(
            %path,
            "APP__DATABASE__URL is not set: using the local SQLite fallback (local profile only)"
        );
    }
    blueprint_db::connect_target(&target, cfg, board_adapters::db::SQLITE_MIGRATIONS)
        .await
        .context("connecting to the database")
}

#[derive(utoipa::OpenApi)]
#[openapi(
    info(
        title = "board service API",
        version = "v1",
        description = "Posts, comments and file uploads. Called through the edge proxy, which checks the bearer token. Errors are application/problem+json (RFC 9457): a malformed body answers 400, 415 or 422, and any operation can answer 500."
    ),
    modifiers(&BearerAuth)
)]
struct ApiDoc;

/// The OpenAPI document of every route this service serves.
fn api_doc() -> utoipa::openapi::OpenApi {
    use utoipa::OpenApi;
    let mut doc = ApiDoc::openapi();
    doc.merge(board_adapters::http::ApiDoc::openapi());
    doc.merge(board_adapters::files_http::ApiDoc::openapi());
    doc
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
    fn api_docs_are_served_only_in_the_local_profile() {
        for profile in Profile::ALL {
            let s = load_for::<Settings>(&PROFILES, profile, Some(placeholder_secrets())).unwrap();
            assert_eq!(s.http.api_docs, profile == Profile::Local, "{profile}");
        }
    }

    #[test]
    fn api_doc_lists_every_route_once() {
        let sources = [
            include_str!("../../adapters/src/http.rs"),
            include_str!("../../adapters/src/files_http.rs"),
        ];
        blueprint_core::http::check_api_doc(
            &api_doc(),
            &sources,
            &["/api/v1/files", "/api/v1/files/{*rest}"],
        )
        .unwrap();
    }

    #[test]
    fn every_profile_loads_when_secrets_are_set() {
        for profile in Profile::ALL {
            load_for::<Settings>(&PROFILES, profile, Some(placeholder_secrets()))
                .unwrap_or_else(|e| panic!("{profile}: {e}"));
        }
    }

    #[test]
    fn rabbitmq_is_the_default_broker_and_needs_its_url() {
        for profile in Profile::ALL {
            let s = load_for::<Settings>(&PROFILES, profile, Some(placeholder_secrets())).unwrap();
            assert_eq!(s.events.provider, Provider::Rabbitmq, "{profile}");
            assert!(s.events.amqp.is_set(), "{profile}");
        }
        let mut env = placeholder_secrets();
        env.remove("APP__EVENTS__AMQP__URL");
        let s = load_for::<Settings>(&PROFILES, Profile::Fly, Some(env)).unwrap();
        assert!(!s.events.amqp.is_set());
    }

    #[test]
    fn only_the_local_profile_falls_back_to_sqlite() {
        let mut env = placeholder_secrets();
        env.remove("APP__DATABASE__URL");
        for profile in Profile::ALL {
            let s = load_for::<Settings>(&PROFILES, profile, Some(env.clone())).unwrap();
            let target = s.database.target(profile);
            match profile {
                Profile::Local => assert!(matches!(target, Ok(Target::SqliteFallback(_)))),
                _ => assert!(target.is_err(), "{profile} must require APP__DATABASE__URL"),
            }
        }
    }
}
