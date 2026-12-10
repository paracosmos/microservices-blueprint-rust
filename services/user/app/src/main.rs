//! user service.
//!
//! `user purge-withdrawn` deletes members withdrawn longer than the retention
//! and exits (the Kubernetes CronJob). Otherwise one process runs three things that share the use cases:
//! REST (through the edge proxy, sign-in, token refresh and the JWKS included), gRPC
//! (member lookups for board) and the Redis Streams consumer (board events). Dependencies are assembled here, in `main`,
//! instead of a DI container: every port gets its adapter as a generic
//! parameter, so the compiler checks the wiring.

use std::net::SocketAddr;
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
use blueprint_db::{DatabaseConfig, Target};
use blueprint_messaging::redis_streams::{self, ConsumerOptions, RedisConfig};
use blueprint_messaging::streams;
use sea_orm::DatabaseConnection;
use serde::Deserialize;
use tokio::sync::Semaphore;
use user_adapters::credentials::LocalCredentials;
use user_adapters::crypto::Argon2Hasher;
use user_adapters::db::{
    SeaOrmNotificationRepository, SeaOrmPushSubscriptions, SeaOrmTermsRepository,
    SeaOrmUserRepository,
};
use user_adapters::events::BoardEventHandler;
use user_adapters::grpc::MemberDirectoryGrpc;
use user_adapters::http::{EndSessions, HttpState, router};
use user_adapters::mail::{MailConfig, SmtpMailer};
use user_adapters::push_http::{MAX_PENDING_TESTS, PushState};
use user_adapters::recovery_codes::{RecoveryConfig, RedisRecoveryCodes};
use user_adapters::recovery_http::{MAX_PENDING_SENDS, RecoveryState};
use user_adapters::webpush::{PushConfig, WebPushSender};
use user_application::{
    MailService, NotificationService, PushService, RecoveryService, TermsService, UserService,
};
use user_auth::{AuthConfig, JwtIssuer, OAuthClients, RedisSessionStore};

mod admin;

const PROFILES: EmbeddedProfiles = blueprint_core::embed_profiles!("../config");
const SERVICE: &str = "user";
const CONSUMER_GROUP: &str = "user-service";

#[derive(Debug, Deserialize)]
struct Settings {
    http: HttpConfig,
    grpc: GrpcConfig,
    telemetry: TelemetryConfig,
    database: DatabaseConfig,
    events: EventsConfig,
    retention: RetentionConfig,
    auth: AuthConfig,
    #[serde(default)]
    admin: admin::AdminConfig,
    #[serde(default)]
    mail: MailConfig,
    #[serde(default)]
    push: PushConfig,
    recovery: RecoveryConfig,
    notification: NotificationConfig,
}

#[derive(Debug, Deserialize)]
struct NotificationConfig {
    /// Web origin that serves `/posts/{id}`, for links in notice mail.
    post_url_base: String,
}

#[derive(Debug, Deserialize)]
struct GrpcConfig {
    addr: SocketAddr,
}

#[derive(Debug, Deserialize)]
struct EventsConfig {
    redis: RedisConfig,
}

#[derive(Debug, Deserialize)]
struct RetentionConfig {
    /// Withdrawn members can restore their account for this many days; then the purge deletes them.
    withdrawn_member_days: u64,
}

impl RetentionConfig {
    fn withdrawn(&self) -> Duration {
        Duration::from_secs(self.withdrawn_member_days * 86_400)
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (profile, settings): (_, Settings) =
        config::load(&PROFILES).context("loading configuration")?;
    let telemetry = telemetry::init(SERVICE, &settings.telemetry)?;
    tracing::info!(%profile, "starting {SERVICE}");

    let result = match std::env::args().nth(1).as_deref() {
        None => run(profile, settings).await,
        Some("purge-withdrawn") => purge_withdrawn(profile, settings).await,
        Some(other) => Err(anyhow::anyhow!(
            "unknown command {other:?}; the only command is purge-withdrawn"
        )),
    };
    if let Err(e) = &result {
        tracing::error!(error = ?e, "{SERVICE} stopped with an error");
    }
    telemetry.shutdown().await;
    result
}

async fn run(profile: config::Profile, mut settings: Settings) -> anyhow::Result<()> {
    // Keys and OAuth settings first: a bad setting stops the service before
    // it opens any connection.
    let issuer = JwtIssuer::new(&settings.auth.jwt).context("loading the JWT signing key")?;
    let jwks = issuer.jwks().clone();
    let oauth = OAuthClients::from_config(&settings.auth.oauth).context("auth.oauth settings")?;
    tracing::info!(providers = ?oauth.enabled(), "OAuth providers");
    let mailer = SmtpMailer::from_env(&settings.mail).context("mail settings")?;
    tracing::info!(enabled = settings.mail.enabled, "mail");
    let push_sender = WebPushSender::from_env(&settings.push).context("push settings")?;
    tracing::info!(enabled = settings.push.enabled, "web push");
    settings
        .recovery
        .validate()
        .map_err(anyhow::Error::msg)
        .context("recovery settings")?;
    if settings.mail.enabled
        && profile != config::Profile::Local
        && settings.notification.post_url_base.contains("localhost")
    {
        tracing::warn!(
            "APP__NOTIFICATION__POST_URL_BASE is a localhost URL; notice mail links will not work"
        );
    }
    let db_target = settings
        .database
        .target(profile)
        .context("database settings")?;
    let admin_plan = settings
        .admin
        .plan(profile, &db_target)
        .context("admin settings")?;

    let db = open_database(profile, &settings.database).await?;
    let consumer = ConsumerOptions::new(streams::BOARD_EVENTS, CONSUMER_GROUP, instance_name());
    let redis = redis_streams::connect_consumer(&settings.events.redis, &consumer)
        .await
        .context("connecting to Redis")?;
    // Refresh tokens, sign-in failure counts and recovery codes share the events Redis.
    let store_redis = redis_streams::connect(&settings.events.redis)
        .await
        .context("connecting to Redis for sessions")?;
    let sessions = RedisSessionStore::new(
        store_redis.clone(),
        settings.auth.refresh.clone(),
        settings.auth.sign_in.clone(),
    );

    // Adapters -> use cases
    let user_repo = SeaOrmUserRepository::new(db.clone());
    let users = Arc::new(UserService::new(user_repo.clone(), Argon2Hasher));
    admin::apply(admin_plan, &users).await?;
    let notifications = Arc::new(NotificationService::new(
        SeaOrmNotificationRepository::new(db.clone()),
        user_repo.clone(),
    ));
    let terms = Arc::new(TermsService::new(
        SeaOrmTermsRepository::new(db.clone()),
        user_repo.clone(),
    ));
    let mail = Arc::new(MailService::new(
        user_repo.clone(),
        mailer.clone(),
        &settings.notification.post_url_base,
    ));
    let push = Arc::new(PushService::new(
        SeaOrmPushSubscriptions::new(db.clone()),
        push_sender,
        user_repo.clone(),
    ));
    let retention = settings.retention.withdrawn();
    let recovery = Arc::new(RecoveryService::new(
        user_repo,
        RedisRecoveryCodes::new(store_redis, settings.recovery.clone()),
        mailer,
        retention,
    ));

    let shutdown = Shutdown::on_signal();

    let end_sessions: Arc<dyn EndSessions> = Arc::new(sessions.clone());
    let app = router(HttpState {
        users: users.clone(),
        notifications: notifications.clone(),
        terms,
        retention,
        sessions: end_sessions.clone(),
    })
    .merge(user_adapters::ops::router(
        users.clone(),
        retention,
        settings.admin.job_token.take(),
    ))
    // The auth module: mounted here today, a service of its own later (services/user/auth/README.md).
    .merge(user_auth::router(
        LocalCredentials(users.clone()),
        issuer,
        sessions,
        jwks,
        oauth,
    ))
    .merge(user_adapters::recovery_http::router(RecoveryState {
        recovery,
        sessions: end_sessions,
        pending: Arc::new(Semaphore::new(MAX_PENDING_SENDS)),
    }))
    .merge(user_adapters::push_http::router(PushState {
        push: push.clone(),
        pending: Arc::new(Semaphore::new(MAX_PENDING_TESTS)),
    }))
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

    tokio::try_join!(
        async {
            blueprint_core::http::serve(settings.http.addr, http_app, shutdown.clone().wait())
                .await
                .context("HTTP server")
        },
        serve_grpc(settings.grpc.addr, users.clone(), shutdown.clone()),
        async {
            redis_streams::consume(
                redis,
                consumer,
                BoardEventHandler::new(notifications, mail, push),
                shutdown.clone(),
            )
            .await
            .context("event consumer")
        },
    )?;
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
    blueprint_db::connect_target(&target, cfg, user_adapters::db::SQLITE_MIGRATIONS)
        .await
        .context("connecting to the database")
}

#[derive(utoipa::OpenApi)]
#[openapi(
    info(
        title = "user service API",
        version = "v1",
        description = "Sign-up, sign-in and tokens, withdrawal and recovery, terms and consents, web push. Called through the edge proxy, which checks the bearer token. Errors are application/problem+json (RFC 9457): a malformed body answers 400, 415 or 422, and any operation can answer 500."
    ),
    modifiers(&BearerAuth)
)]
struct ApiDoc;

/// The OpenAPI document of every route this service serves.
fn api_doc() -> utoipa::openapi::OpenApi {
    use utoipa::OpenApi;
    let mut doc = ApiDoc::openapi();
    doc.merge(user_adapters::http::ApiDoc::openapi());
    doc.merge(user_auth::http::ApiDoc::openapi());
    doc.merge(user_adapters::recovery_http::ApiDoc::openapi());
    doc.merge(user_adapters::push_http::ApiDoc::openapi());
    doc.merge(user_adapters::ops::ApiDoc::openapi());
    doc
}

fn readiness(db: DatabaseConnection) -> Router {
    health_routes_with(move || {
        let db = db.clone();
        async move { db.ping().await.is_ok() }
    })
}

async fn serve_grpc<R, H>(
    addr: SocketAddr,
    users: Arc<UserService<R, H>>,
    shutdown: Shutdown,
) -> anyhow::Result<()>
where
    R: user_application::UserRepository,
    H: user_application::PasswordHasher,
{
    // grpc.health.v1.Health for probes and grpcurl.
    let (reporter, health) = tonic_health::server::health_reporter();
    reporter
        .set_serving::<blueprint_proto_server::Server<R, H>>()
        .await;

    tracing::info!(%addr, "gRPC server listening");
    tonic::transport::Server::builder()
        // One span per call, joined to the caller's trace (traceparent).
        .layer(blueprint_core::http::trace_layer_for::<tonic::body::Body>())
        .add_service(health)
        .add_service(MemberDirectoryGrpc::server(users))
        .serve_with_shutdown(addr, shutdown.wait())
        .await
        .context("gRPC server")
}

/// Type alias module so the health reporter can name the service.
mod blueprint_proto_server {
    pub type Server<R, H> =
        blueprint_proto::user::v1::member_directory_server::MemberDirectoryServer<
            user_adapters::grpc::MemberDirectoryGrpc<R, H>,
        >;
}

/// One purge run: deletes members withdrawn longer than the retention, in
/// batches, then exits. Idempotent, so a retried or overlapping run is safe.
async fn purge_withdrawn(profile: config::Profile, settings: Settings) -> anyhow::Result<()> {
    let db = open_database(profile, &settings.database).await?;
    let users = UserService::new(SeaOrmUserRepository::new(db), Argon2Hasher);
    let purged = users
        .purge_withdrawn(settings.retention.withdrawn())
        .await
        .context("purging withdrawn members")?;
    tracing::info!(count = purged, "purged withdrawn members");
    Ok(())
}

#[cfg(test)]
mod tests {

    use blueprint_core::config::{Profile, load_for, placeholder_secrets};

    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn api_docs_are_served_only_in_the_local_profile() {
        for profile in Profile::ALL {
            let s = load_for::<Settings>(&PROFILES, profile, Some(placeholder_secrets())).unwrap();
            assert_eq!(s.http.api_docs, profile == Profile::Local, "{profile}");
        }
    }

    /// Paths routed in `src` outside its tests: `.route("...")` literals and
    /// `&str` constants.
    fn routed_paths(src: &str) -> Vec<String> {
        let code = src.split("#[cfg(test)]").next().unwrap_or_default();
        let mut paths = Vec::new();
        for (marker, rest) in [(".route(", code), ("&str = ", code)] {
            for part in rest.split(marker).skip(1) {
                let part = part.trim_start();
                if let Some(lit) = part.strip_prefix('"').and_then(|p| p.split('"').next())
                    && lit.starts_with('/')
                {
                    paths.push(lit.to_string());
                }
            }
        }
        paths
    }

    #[test]
    fn api_doc_lists_every_route_once() {
        let doc = api_doc();
        let routed: BTreeSet<String> = [
            include_str!("../../adapters/src/http.rs"),
            include_str!("../../adapters/src/ops.rs"),
            include_str!("../../adapters/src/recovery_http.rs"),
            include_str!("../../adapters/src/push_http.rs"),
            include_str!("../../auth/src/http.rs"),
            include_str!("../../auth/src/oauth.rs"),
        ]
        .into_iter()
        .flat_map(routed_paths)
        .filter(|p| !["/.well-known/jwks.json"].contains(&p.as_str()))
        .collect();
        let documented: BTreeSet<String> = doc.paths.paths.keys().cloned().collect();
        assert_eq!(
            documented, routed,
            "routes without #[utoipa::path] or ApiDoc entry"
        );

        let ids: Vec<String> = doc
            .paths
            .paths
            .values()
            .flat_map(|item| {
                [
                    &item.get,
                    &item.put,
                    &item.post,
                    &item.delete,
                    &item.options,
                    &item.head,
                    &item.patch,
                    &item.trace,
                ]
                .into_iter()
                .flatten()
                .map(|op| op.operation_id.clone().unwrap_or_default())
            })
            .collect();
        let unique: BTreeSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len(), "duplicate operation ids: {ids:?}");
    }

    #[test]
    fn every_profile_loads_when_secrets_are_set() {
        let secrets = placeholder_secrets();
        for profile in Profile::ALL {
            load_for::<Settings>(&PROFILES, profile, Some(secrets.clone()))
                .unwrap_or_else(|e| panic!("{profile}: {e}"));
        }
    }

    #[test]
    fn oauth_is_off_in_every_profile() {
        for profile in Profile::ALL {
            let s = load_for::<Settings>(&PROFILES, profile, Some(placeholder_secrets())).unwrap();
            let clients = OAuthClients::from_config(&s.auth.oauth).unwrap();
            assert!(clients.enabled().is_empty(), "{profile}");
        }
    }

    #[test]
    fn oauth_enabled_from_the_environment_without_keys_is_rejected() {
        let mut env = placeholder_secrets();
        env.insert("APP__AUTH__OAUTH__GOOGLE__ENABLED".into(), "true".into());
        let s = load_for::<Settings>(&PROFILES, Profile::Fly, Some(env)).unwrap();
        assert!(OAuthClients::from_config(&s.auth.oauth).is_err());
    }

    #[test]
    fn only_the_local_profile_seeds_an_admin() {
        let mut env = placeholder_secrets();
        env.remove("APP__DATABASE__URL");
        for profile in Profile::ALL {
            let s = load_for::<Settings>(&PROFILES, profile, Some(env.clone())).unwrap();
            let seeds = s.admin.local_seed;
            assert_eq!(seeds, profile == Profile::Local, "{profile}");
            if seeds {
                let target = s.database.target(profile).unwrap();
                assert!(matches!(
                    s.admin.plan(profile, &target),
                    Ok(admin::Plan::LocalSeed)
                ));
            }
        }
    }

    #[test]
    fn the_bootstrap_pair_comes_from_the_environment() {
        let mut env = placeholder_secrets();
        env.insert(
            "APP__ADMIN__BOOTSTRAP_EMAIL".into(),
            "root@example.com".into(),
        );
        env.insert(
            "APP__ADMIN__BOOTSTRAP_PASSWORD".into(),
            "long-enough-passphrase".into(),
        );
        let s = load_for::<Settings>(&PROFILES, Profile::Fly, Some(env)).unwrap();
        let target = s.database.target(Profile::Fly).unwrap();
        assert!(matches!(
            s.admin.plan(Profile::Fly, &target),
            Ok(admin::Plan::Bootstrap { .. })
        ));
    }

    #[test]
    fn a_digits_only_bootstrap_password_is_kept_as_written() {
        let mut env = placeholder_secrets();
        env.insert(
            "APP__ADMIN__BOOTSTRAP_EMAIL".into(),
            "root@example.com".into(),
        );
        env.insert(
            "APP__ADMIN__BOOTSTRAP_PASSWORD".into(),
            "012345678901234567890123".into(),
        );
        let s = load_for::<Settings>(&PROFILES, Profile::Fly, Some(env)).unwrap();
        assert_eq!(
            s.admin.bootstrap_password.unwrap().expose(),
            "012345678901234567890123"
        );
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
