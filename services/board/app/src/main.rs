//! board service.
//!
//! Runs REST (through the edge proxy), the outbox relay that publishes
//! board events to the broker (RabbitMQ, or Redis Streams), the consumer
//! of user's member events that keeps the author copy, and with search on,
//! the indexer that keeps the search index (a projection in a separate
//! store) from board's own events. Refuses writes from members user
//! revoked (the list in Redis).
//! `board reindex-search` rebuilds the search index from the database and
//! exits. Dependencies are assembled here, in `main`, instead of a DI
//! container.

use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use blueprint_core::config::EmbeddedProfiles;
use blueprint_core::flags::{self, Flags, FlagsConfig};
use blueprint_core::http::BearerAuth;
use blueprint_core::http::{HttpConfig, health_routes_with, instance_name};
use blueprint_core::idempotency::{self, IdempotencyConfig, redis::RedisStore};
use blueprint_core::shutdown::Shutdown;
use blueprint_core::telemetry::TelemetryConfig;
use blueprint_core::{config, telemetry};
use blueprint_db::outbox::SeaOrmOutbox;
use blueprint_db::{DatabaseConfig, Target};
use blueprint_messaging::amqp::AmqpConfig;
use blueprint_messaging::outbox::{RelaySchedule, run_relay};
use blueprint_messaging::redis_streams::{self, RedisConfig};
use blueprint_messaging::{Provider, Publisher, Subscription};
use blueprint_storage::StorageConfig;
use board_adapters::admin_db::SeaOrmModerationStore;
use board_adapters::admin_files_db::SeaOrmFileModerationStore;
use board_adapters::admin_files_http::{self, AdminFileState};
use board_adapters::admin_http::{self, AdminState};
use board_adapters::authors_db::SeaOrmAuthorProfiles;
use board_adapters::db::SeaOrmPostStore;
use board_adapters::events::{EnvelopeFactory, MemberEventHandler, SearchIndexHandler};
use board_adapters::files_db::SeaOrmFileRepository;
use board_adapters::files_http::{self, FileState, run_sweep};
use board_adapters::http::{HttpState, router};
use board_adapters::likes_db::SeaOrmLikeStore;
use board_adapters::members::RedisMemberAccess;
use board_adapters::read_db::SeaOrmBoardReadModel;
use board_adapters::reports_db::SeaOrmReportStore;
use board_adapters::reports_http::{self, ReportState};
use board_adapters::search_db::SeaOrmPostSource;
use board_adapters::search_http::{self, SearchState};
use board_adapters::search_os::{OpenSearchIndex, SearchConfig};
use board_adapters::storage::FileStorage;
use board_application::authors::AuthorService;
use board_application::commands::BoardCommands;
use board_application::file_moderation::FileModeration;
use board_application::files::FileService;
use board_application::moderation::Moderation;
use board_application::queries::BoardQueries;
use board_application::reports::Reports;
use board_application::search::SearchService;
use sea_orm::DatabaseConnection;
use serde::Deserialize;

const PROFILES: EmbeddedProfiles = blueprint_core::embed_profiles!("../config");
const SERVICE: &str = "board";
const CONSUMER_GROUP: &str = "board-service";
/// The indexer's own group on board.events, so it keeps its place apart
/// from other consumers.
const SEARCH_GROUP: &str = "board-search";

#[derive(Debug, Deserialize)]
struct Settings {
    http: HttpConfig,
    telemetry: TelemetryConfig,
    database: DatabaseConfig,
    events: EventsConfig,
    storage: StorageConfig,
    search: SearchConfig,
    reports: ReportsConfig,
    #[serde(default)]
    flags: FlagsConfig,
    #[serde(default)]
    idempotency: IdempotencyConfig,
}

#[derive(Debug, Deserialize)]
struct ReportsConfig {
    /// Open reports, each from another member, that hide a post.
    hide_threshold: NonZeroU64,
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

    let result = match std::env::args().nth(1).as_deref() {
        None => run(profile, settings).await,
        Some("reindex-search") => reindex_search(profile, settings).await,
        Some(other) => Err(anyhow::anyhow!(
            "unknown command {other:?}; the command is reindex-search"
        )),
    };
    if let Err(e) = &result {
        tracing::error!(error = ?e, "{SERVICE} stopped with an error");
    }
    telemetry.shutdown().await;
    result
}

async fn run(profile: config::Profile, settings: Settings) -> anyhow::Result<()> {
    // Checked before anything connects, so a missing storage key fails fast.
    let storage = if settings.storage.enabled {
        Some(FileStorage(settings.storage.build()?))
    } else {
        None
    };
    // The search breaker exports its state when it is made; the recorder must exist first.
    blueprint_core::metrics::install();
    let search = settings
        .search
        .enabled
        .then(|| OpenSearchIndex::new(&settings.search))
        .transpose()
        .map_err(|e| anyhow::anyhow!(e.0))?;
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
    let commands = Arc::new(BoardCommands::new(
        SeaOrmPostStore::new(db.clone()),
        EnvelopeFactory,
        members.clone(),
        SeaOrmLikeStore::new(db.clone()),
    ));
    let moderation = Arc::new(Moderation::new(
        SeaOrmModerationStore::new(db.clone()),
        EnvelopeFactory,
        members.clone(),
    ));
    let reports = Arc::new(Reports::new(
        SeaOrmReportStore::new(db.clone()),
        EnvelopeFactory,
        members.clone(),
        settings.reports.hide_threshold,
    ));
    let file_moderation = Arc::new(FileModeration::new(
        SeaOrmFileModerationStore::new(db.clone()),
        storage.clone(),
        members.clone(),
    ));
    let queries = Arc::new(BoardQueries::new(SeaOrmBoardReadModel::new(db.clone())));

    let shutdown = Shutdown::on_signal();
    let flags = Flags::init(&settings.flags, shutdown.clone()).await?;
    let (file_routes, sweep) = match storage {
        Some(storage) => {
            let files = Arc::new(FileService::new(
                SeaOrmFileRepository::new(db.clone()),
                storage,
                members,
            ));
            let sweep = tokio::spawn(run_sweep(files.clone(), SWEEP_EVERY, shutdown.clone()));
            (files_http::router(FileState { files }), Some(sweep))
        }
        None => (files_http::disabled_router(), None),
    };
    let authors = Arc::new(AuthorService::new(
        SeaOrmAuthorProfiles::new(db.clone()),
        SeaOrmLikeStore::new(db.clone()),
        SeaOrmReportStore::new(db.clone()),
    ));
    if let Some(index) = &search {
        // Not fatal: search answers 503 and the indexer retries until the engine answers.
        if let Err(e) = index.ensure_ready().await {
            tracing::warn!(error = %e.0, "search index is not ready");
        }
    }
    let breaker = search.as_ref().map(OpenSearchIndex::breaker);
    let search =
        search.map(|index| Arc::new(SearchService::new(SeaOrmPostSource::new(db.clone()), index)));
    let search_routes = match &search {
        Some(search) => search_http::router(SearchState {
            search: search.clone(),
            breaker,
        }),
        None => search_http::disabled_router(),
    };
    let search_routes = flags::gate(
        search_routes,
        flags,
        search_http::FLAG,
        true,
        search_http::SWITCHED_OFF,
    );
    tracing::info!(enabled = search.is_some(), "search");
    let app = router(HttpState { commands, queries })
        .merge(reports_http::router(ReportState { reports }))
        .merge(admin_http::router(AdminState { moderation }))
        .merge(admin_files_http::router(AdminFileState {
            files: file_moderation,
        }))
        .merge(file_routes)
        .merge(search_routes);
    let app = idempotency::apply(app, SERVICE, idempotency_store, &settings.idempotency)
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
        board_contracts::STREAM,
        RelaySchedule::from_settings(
            settings.events.relay_interval_ms,
            settings.events.outbox_retention_days,
        ),
        shutdown.clone(),
    ));
    let sub = Subscription {
        stream: user_contracts::STREAM,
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
        async {
            let Some(search) = search else {
                return Ok(());
            };
            let sub = Subscription {
                stream: board_contracts::STREAM,
                group: SEARCH_GROUP,
                consumer: instance_name(),
            };
            blueprint_messaging::consume(
                settings.events.provider,
                &settings.events.amqp,
                &settings.events.redis,
                sub,
                SearchIndexHandler::new(search),
                shutdown.clone(),
            )
            .await
            .map_err(anyhow::Error::msg)
        },
    )?;
    // The relay stops on the same signal and makes a last pass.
    if let Err(e) = relay.await {
        tracing::error!(error = %e, "outbox relay stopped abnormally");
    }
    if let Some(sweep) = sweep {
        let _ = sweep.await;
    }
    Ok(())
}

/// Rebuilds the search index from the database into a new index and
/// switches searches to it. Writes made meanwhile are kept.
async fn reindex_search(profile: config::Profile, settings: Settings) -> anyhow::Result<()> {
    anyhow::ensure!(
        settings.search.enabled,
        "search is off: set APP__SEARCH__ENABLED=true and APP__SEARCH__URL"
    );
    let index = OpenSearchIndex::new(&settings.search).map_err(|e| anyhow::anyhow!(e.0))?;
    let db = open_database(profile, &settings.database).await?;
    let search = SearchService::new(SeaOrmPostSource::new(db), index);
    let posts = search
        .rebuild()
        .await
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    tracing::info!(posts, "search index rebuilt");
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
    doc.merge(board_adapters::reports_http::ApiDoc::openapi());
    doc.merge(board_adapters::admin_http::ApiDoc::openapi());
    doc.merge(board_adapters::admin_files_http::ApiDoc::openapi());
    doc.merge(board_adapters::files_http::ApiDoc::openapi());
    doc.merge(board_adapters::search_http::ApiDoc::openapi());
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
            include_str!("../../adapters/src/reports_http.rs"),
            include_str!("../../adapters/src/admin_http.rs"),
            include_str!("../../adapters/src/admin_files_http.rs"),
            include_str!("../../adapters/src/files_http.rs"),
            include_str!("../../adapters/src/search_http.rs"),
        ];
        blueprint_core::http::check_api_doc(
            &api_doc(),
            &sources,
            &["/api/v1/files", "/api/v1/files/{*rest}"],
        )
        .unwrap();
    }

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
    fn three_reports_hide_a_post_unless_set_otherwise_and_never_none() {
        let load = |threshold: Option<&str>| {
            let mut env = placeholder_secrets();
            if let Some(n) = threshold {
                env.insert("APP__REPORTS__HIDE_THRESHOLD".into(), n.into());
            }
            load_for::<Settings>(&PROFILES, Profile::Fly, Some(env))
                .map(|s| s.reports.hide_threshold.get())
        };
        assert_eq!(load(None).unwrap(), 3);
        assert_eq!(load(Some("5")).unwrap(), 5);
        assert!(load(Some("0")).is_err());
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
