//! user service.
//!
//! One process runs three things that share the use cases:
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
use blueprint_core::http::{HttpConfig, health_routes_with, instance_name};
use blueprint_core::shutdown::Shutdown;
use blueprint_core::telemetry::TelemetryConfig;
use blueprint_core::{config, telemetry};
use blueprint_db::{DatabaseConfig, Target};
use blueprint_messaging::redis_streams::{self, ConsumerOptions, RedisConfig};
use blueprint_messaging::streams;
use sea_orm::DatabaseConnection;
use serde::Deserialize;
use user_adapters::credentials::LocalCredentials;
use user_adapters::crypto::Argon2Hasher;
use user_adapters::db::{
    SeaOrmNotificationRepository, SeaOrmTermsRepository, SeaOrmUserRepository,
};
use user_adapters::events::BoardEventHandler;
use user_adapters::grpc::MemberDirectoryGrpc;
use user_adapters::http::{HttpState, router};
use user_application::{NotificationService, TermsService, UserService};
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
    /// Withdrawn members are hard-deleted after this many days.
    withdrawn_member_days: u64,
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
    // Keys and OAuth settings first: a bad setting stops the service before
    // it opens any connection.
    let issuer = JwtIssuer::new(&settings.auth.jwt).context("loading the JWT signing key")?;
    let jwks = issuer.jwks().clone();
    let oauth = OAuthClients::from_config(&settings.auth.oauth).context("auth.oauth settings")?;
    tracing::info!(providers = ?oauth.enabled(), "OAuth providers");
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
    // Refresh tokens and sign-in failure counts share the events Redis.
    let sessions = RedisSessionStore::new(
        redis_streams::connect(&settings.events.redis)
            .await
            .context("connecting to Redis for sessions")?,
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
        user_repo,
    ));

    let shutdown = Shutdown::on_signal();

    let http_app = router(HttpState {
        users: users.clone(),
        notifications: notifications.clone(),
        terms,
    })
    // The auth module: mounted here today, a service of its own later (services/user/auth/README.md).
    .merge(user_auth::router(
        LocalCredentials(users.clone()),
        issuer,
        sessions,
        jwks,
        oauth,
    ))
    .merge(readiness(db.clone()))
    .layer(axum::middleware::map_response(
        blueprint_core::error::rejections_as_problems,
    ))
    .layer(blueprint_core::http::trace_layer());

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
                BoardEventHandler::new(notifications),
                shutdown.clone(),
            )
            .await
            .context("event consumer")
        },
        purge_withdrawn(
            users,
            Duration::from_secs(settings.retention.withdrawn_member_days * 86_400),
            shutdown.clone()
        ),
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

/// Hard-deletes withdrawn members once a day. Safe to run on every
/// instance: the delete is idempotent.
async fn purge_withdrawn<R, H>(
    users: Arc<UserService<R, H>>,
    older_than: Duration,
    shutdown: Shutdown,
) -> anyhow::Result<()>
where
    R: user_application::UserRepository,
    H: user_application::PasswordHasher,
{
    let stop = shutdown.wait();
    tokio::pin!(stop);
    let mut tick = tokio::time::interval(Duration::from_secs(86_400));
    loop {
        tokio::select! {
            () = &mut stop => return Ok(()),
            _ = tick.tick() => match users.purge_withdrawn(older_than).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(count = n, "purged withdrawn members"),
                Err(e) => tracing::warn!(error = %e, "purging withdrawn members failed"),
            },
        }
    }
}

#[cfg(test)]
mod tests {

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
