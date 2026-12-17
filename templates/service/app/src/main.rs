//! tmplsvc service.
//!
//! Runs REST (through the edge proxy) and the outbox relay that publishes
//! tmplsvc events to the broker (RabbitMQ, or Redis Streams). Refuses
//! requests from members user revoked (the list in Redis). Dependencies are
//! assembled here, in `main`, instead of a DI container.

use std::sync::Arc;

use anyhow::Context;
use axum::Router;
use blueprint_core::config::EmbeddedProfiles;
use blueprint_core::http::{BearerAuth, HttpConfig, health_routes_with};
use blueprint_core::idempotency::{self, IdempotencyConfig, redis::RedisStore};
use blueprint_core::shutdown::Shutdown;
use blueprint_core::telemetry::TelemetryConfig;
use blueprint_core::{config, telemetry};
use blueprint_db::outbox::SeaOrmOutbox;
use blueprint_db::{DatabaseConfig, Target};
use blueprint_messaging::amqp::AmqpConfig;
use blueprint_messaging::outbox::{RelaySchedule, run_relay};
use blueprint_messaging::redis_streams::{self, RedisConfig};
use blueprint_messaging::{Provider, Publisher};
use sea_orm::DatabaseConnection;
use serde::Deserialize;
use tmplsvc_adapters::admin_http::{self, AdminState};
use tmplsvc_adapters::db::SeaOrmItemStore;
use tmplsvc_adapters::events::EnvelopeFactory;
use tmplsvc_adapters::http::{self, HttpState};
use tmplsvc_adapters::members::RedisMemberAccess;
use tmplsvc_adapters::read_db::SeaOrmItemReadModel;
use tmplsvc_application::commands::ItemCommands;
use tmplsvc_application::queries::{AdminItemQueries, ItemQueries};

const PROFILES: EmbeddedProfiles = blueprint_core::embed_profiles!("../config");
const SERVICE: &str = "tmplsvc";

#[derive(Debug, Deserialize)]
struct Settings {
    http: HttpConfig,
    telemetry: TelemetryConfig,
    database: DatabaseConfig,
    events: EventsConfig,
    #[serde(default)]
    idempotency: IdempotencyConfig,
}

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

    let idempotency_store = Arc::new(RedisStore::new(redis.clone()));
    let members = RedisMemberAccess::new(redis);
    let commands = Arc::new(ItemCommands::new(
        SeaOrmItemStore::new(db.clone()),
        EnvelopeFactory,
        members.clone(),
    ));
    let read = SeaOrmItemReadModel::new(db.clone());
    let routes = http::router(HttpState {
        commands: commands.clone(),
        queries: Arc::new(ItemQueries::new(read.clone())),
    })
    .merge(admin_http::router(AdminState {
        commands,
        queries: Arc::new(AdminItemQueries::new(read, members)),
    }));
    let app = idempotency::apply(routes, SERVICE, idempotency_store, &settings.idempotency)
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

    let shutdown = Shutdown::on_signal();
    let relay = tokio::spawn(run_relay(
        SeaOrmOutbox::new(db),
        publisher,
        tmplsvc_contracts::STREAM,
        RelaySchedule::from_settings(
            settings.events.relay_interval_ms,
            settings.events.outbox_retention_days,
        ),
        shutdown.clone(),
    ));
    blueprint_core::http::serve(settings.http.addr, http_app, shutdown.wait())
        .await
        .context("HTTP server")?;
    // The relay stops on the same signal and makes a last pass.
    if let Err(e) = relay.await {
        tracing::error!(error = %e, "outbox relay stopped abnormally");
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
    blueprint_db::connect_target(&target, cfg, tmplsvc_adapters::db::SQLITE_MIGRATIONS)
        .await
        .context("connecting to the database")
}

#[derive(utoipa::OpenApi)]
#[openapi(
    info(
        title = "tmplsvc service API",
        version = "v1",
        description = "Items, and the administrators' list, delete and audit log. Called through the edge proxy, which checks the bearer token. Errors are application/problem+json (RFC 9457): a malformed body answers 400, 415 or 422, and any operation can answer 500."
    ),
    modifiers(&BearerAuth)
)]
struct ApiDoc;

/// The OpenAPI document of every route this service serves.
fn api_doc() -> utoipa::openapi::OpenApi {
    use utoipa::OpenApi;
    let mut doc = ApiDoc::openapi();
    doc.merge(tmplsvc_adapters::http::ApiDoc::openapi());
    doc.merge(tmplsvc_adapters::admin_http::ApiDoc::openapi());
    blueprint_core::idempotency::document(
        &mut doc,
        &blueprint_core::idempotency::routes_of(&PROFILES),
    );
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
    fn idempotency_routes_are_the_same_everywhere_and_documented() {
        blueprint_core::idempotency::check_routes(&api_doc(), &PROFILES).unwrap();
        assert!(!blueprint_core::idempotency::routes_of(&PROFILES).is_empty());
    }

    #[test]
    fn the_committed_openapi_document_is_current() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../../openapi/{SERVICE}.json"));
        blueprint_core::http::check_openapi_file(&api_doc(), &path).unwrap();
    }

    #[test]
    fn every_profile_loads_when_secrets_are_set() {
        for profile in Profile::ALL {
            load_for::<Settings>(&PROFILES, profile, Some(placeholder_secrets()))
                .unwrap_or_else(|e| panic!("{profile}: {e}"));
        }
    }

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
            include_str!("../../adapters/src/admin_http.rs"),
        ];
        blueprint_core::http::check_api_doc(&api_doc(), &sources, &[]).unwrap();
    }

    #[test]
    fn rabbitmq_is_the_default_broker() {
        for profile in Profile::ALL {
            let s = load_for::<Settings>(&PROFILES, profile, Some(placeholder_secrets())).unwrap();
            assert_eq!(s.events.provider, Provider::Rabbitmq, "{profile}");
        }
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
