//! user service.
//!
//! `user purge-withdrawn` deletes members withdrawn longer than the retention
//! and exits (the Kubernetes CronJob); `user republish-members` records every
//! member's snapshot again and exits. Otherwise one process runs three things that share the use cases:
//! REST (through the edge proxy, sign-in, token refresh and the JWKS included), the event
//! consumer (board events, from RabbitMQ or Redis Streams) and the outbox relay (member events). Dependencies are assembled here, in `main`,
//! instead of a DI container: every port gets its adapter as a generic
//! parameter, so the compiler checks the wiring.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use blueprint_core::config::EmbeddedProfiles;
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
use sea_orm::DatabaseConnection;
use serde::Deserialize;
use tokio::sync::Semaphore;
use user_adapters::admin_db::SeaOrmMemberAdmin;
use user_adapters::admin_http::{AdminState, refuse_suspended};
use user_adapters::avatar_http::AvatarState;
use user_adapters::credentials::{LocalCredentials, LocalLinks};
use user_adapters::crypto::Argon2Hasher;
use user_adapters::db::{
    SeaOrmNotificationRepository, SeaOrmPushSubscriptions, SeaOrmTermsRepository,
    SeaOrmUserRepository,
};
use user_adapters::email_verification_http::EmailVerificationState;
use user_adapters::events::BoardEventHandler;
use user_adapters::http::{HttpState, MemberSessions, RedisMemberSessions, router};
use user_adapters::mail::{MailConfig, MailSender};
use user_adapters::password_reset_http::PasswordResetState;
use user_adapters::photo_store::StoredPhotos;
use user_adapters::push_http::PushState;
use user_adapters::recovery_codes::{CodePurpose, RecoveryConfig, RedisRecoveryCodes};
use user_adapters::recovery_http::{MAX_PENDING_SENDS, RecoveryState};
use user_adapters::revoked::RedisRevokedMembers;
use user_adapters::verification_tokens::RedisVerificationTokens;
use user_adapters::webpush::{PushConfig, WebPushSender};
use user_application::{
    AdminMembers, AvatarService, EmailVerificationService, LocalLinkService, MailService,
    NotificationService, PasswordResetService, PushService, RecoveryService, TermsService,
    UserService,
};
use user_auth::{AuthConfig, JwtIssuer, Mfa, OAuthClients, RedisSessionStore};

mod admin;

const PROFILES: EmbeddedProfiles = blueprint_core::embed_profiles!("../config");
const SERVICE: &str = "user";
const CONSUMER_GROUP: &str = "user-service";

#[derive(Debug, Deserialize)]
struct Settings {
    http: HttpConfig,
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
    #[serde(default)]
    idempotency: IdempotencyConfig,
    /// Uploaded profile photos.
    storage: StorageConfig,
}

#[derive(Debug, Deserialize)]
struct NotificationConfig {
    /// Web origin that serves `/posts/{id}` and `/verify-email`, for links in mail.
    post_url_base: String,
}

#[derive(Debug, Deserialize)]
struct EventsConfig {
    #[serde(default)]
    provider: Provider,
    /// Its url is required with provider `rabbitmq`.
    #[serde(default)]
    amqp: AmqpConfig,
    /// Always required: sessions, sign-in counts and recovery codes live here.
    redis: RedisConfig,
    /// How often the outbox relay looks for new events.
    relay_interval_ms: u64,
    /// Published outbox rows are deleted after this many days.
    outbox_retention_days: u64,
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
        Some("republish-members") => republish_members(profile, settings).await,
        Some("reencrypt-totp") => reencrypt_totp(profile, settings).await,
        Some(other) => Err(anyhow::anyhow!(
            "unknown command {other:?}; the commands are purge-withdrawn, republish-members and reencrypt-totp"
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
    let mfa = Mfa::from_config(&settings.auth.mfa).context("auth.mfa settings")?;
    tracing::info!(enabled = mfa.enabled(), "TOTP two-step sign-in");
    let mailer = MailSender::from_env(&settings.mail).context("mail settings")?;
    tracing::info!(enabled = settings.mail.enabled, provider = ?settings.mail.provider, "mail");
    let photos = photo_store(&settings.storage)?;
    tracing::info!(enabled = settings.storage.enabled, "file storage");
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
            "APP__NOTIFICATION__POST_URL_BASE is a localhost URL; links in mail will not work"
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

    anyhow::ensure!(
        settings.events.provider != Provider::Rabbitmq || settings.events.amqp.is_set(),
        "events.provider is rabbitmq: set APP__EVENTS__AMQP__URL"
    );

    let db = open_database(profile, &settings.database).await?;
    // Refresh tokens, sign-in failure counts and recovery codes live in the events Redis.
    let store_redis = redis_streams::connect(&settings.events.redis)
        .await
        .context("connecting to Redis for sessions")?;
    let events = &settings.events;
    let publisher = Publisher::for_provider(
        events.provider,
        &events.amqp,
        &store_redis,
        &events.redis,
        SERVICE,
    )
    .map_err(anyhow::Error::msg)?;
    let idempotency_store = Arc::new(RedisStore::new(store_redis.clone()));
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
    let admin_members = Arc::new(AdminMembers::new(SeaOrmMemberAdmin::new(db.clone())));
    let retention = settings.retention.withdrawn();
    let codes =
        |purpose| RedisRecoveryCodes::new(store_redis.clone(), settings.recovery.clone(), purpose);
    let password_reset = Arc::new(PasswordResetService::new(
        user_repo.clone(),
        Argon2Hasher,
        codes(CodePurpose::PasswordReset),
        mailer.clone(),
    ));
    let local_links = Arc::new(LocalLinkService::new(
        user_repo.clone(),
        Argon2Hasher,
        codes(CodePurpose::LocalLink),
        mailer.clone(),
    ));
    let verification = Arc::new(EmailVerificationService::new(
        user_repo.clone(),
        RedisVerificationTokens::new(store_redis.clone(), settings.mail.verification_daily_limit),
        mailer.clone(),
        &settings.notification.post_url_base,
    ));
    let avatars = Arc::new(AvatarService::new(user_repo.clone(), photos));
    let recovery = Arc::new(RecoveryService::new(
        user_repo,
        codes(CodePurpose::Recovery),
        mailer,
        retention,
    ));

    let shutdown = Shutdown::on_signal();

    let end_sessions: Arc<dyn MemberSessions> = Arc::new(RedisMemberSessions {
        tokens: sessions.clone(),
        revoked: RedisRevokedMembers::new(store_redis, settings.auth.jwt.access_ttl_secs),
    });
    let pending_codes = Arc::new(Semaphore::new(MAX_PENDING_SENDS));
    let email_verification = EmailVerificationState {
        verification,
        pending: Arc::new(Semaphore::new(MAX_PENDING_SENDS)),
    };
    let routes = router(HttpState {
        users: users.clone(),
        notifications: notifications.clone(),
        terms: terms.clone(),
        retention,
        sessions: end_sessions.clone(),
        sign_up_mail: Arc::new(email_verification.clone()),
    })
    .merge(user_adapters::admin_http::router(AdminState {
        members: admin_members.clone(),
        sessions: end_sessions.clone(),
    }))
    .merge(user_adapters::admin_terms_http::router(terms))
    .merge(user_adapters::avatar_http::router(AvatarState {
        avatars: avatars.clone(),
        sessions: end_sessions.clone(),
    }))
    .merge(user_adapters::ops::router(
        users.clone(),
        avatars,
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
        mfa,
        LocalLinks(local_links),
    ))
    .merge(user_adapters::recovery_http::router(RecoveryState {
        recovery,
        sessions: end_sessions.clone(),
        pending: pending_codes.clone(),
    }))
    .merge(user_adapters::password_reset_http::router(
        PasswordResetState {
            reset: password_reset,
            sessions: end_sessions,
            pending: pending_codes,
        },
    ))
    .merge(user_adapters::email_verification_http::router(
        email_verification,
    ))
    .merge(user_adapters::push_http::router(PushState {
        push: push.clone(),
    }));
    let app = idempotency::apply(routes, SERVICE, idempotency_store, &settings.idempotency)
        .merge(blueprint_core::http::api_docs(
            settings.http.api_docs,
            api_doc,
        ))
        .layer(axum::middleware::from_fn_with_state(
            admin_members,
            refuse_suspended,
        ))
        .merge(readiness(db.clone()))
        .layer(axum::middleware::map_response(
            blueprint_core::error::rejections_as_problems,
        ));
    let http_app =
        blueprint_core::metrics::instrument(app).layer(blueprint_core::http::trace_layer());

    // Member snapshots for the copies other services keep (user.member.changed).
    let relay = tokio::spawn(run_relay(
        SeaOrmOutbox::new(db.clone()),
        publisher,
        user_contracts::STREAM,
        RelaySchedule::from_settings(
            settings.events.relay_interval_ms,
            settings.events.outbox_retention_days,
        ),
        shutdown.clone(),
    ));
    tokio::try_join!(
        async {
            blueprint_core::http::serve(settings.http.addr, http_app, shutdown.clone().wait())
                .await
                .context("HTTP server")
        },
        async {
            let sub = Subscription {
                stream: board_contracts::STREAM,
                group: CONSUMER_GROUP,
                consumer: instance_name(),
            };
            blueprint_messaging::consume(
                settings.events.provider,
                &settings.events.amqp,
                &settings.events.redis,
                sub,
                BoardEventHandler::new(notifications, mail, push),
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
        description = "Sign-up, sign-in and tokens, withdrawal and recovery, password reset, email verification, terms and consents, web push, and the administrators' API for members and terms. Called through the edge proxy, which checks the bearer token. Errors are application/problem+json (RFC 9457): a malformed body answers 400, 415 or 422, and any operation can answer 500."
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
    doc.merge(user_adapters::password_reset_http::ApiDoc::openapi());
    doc.merge(user_adapters::email_verification_http::ApiDoc::openapi());
    doc.merge(user_adapters::push_http::ApiDoc::openapi());
    doc.merge(user_adapters::avatar_http::ApiDoc::openapi());
    doc.merge(user_adapters::admin_http::ApiDoc::openapi());
    doc.merge(user_adapters::admin_terms_http::ApiDoc::openapi());
    doc.merge(user_adapters::ops::ApiDoc::openapi());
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

/// One purge run: deletes members withdrawn longer than the retention, in
/// batches, then exits. Idempotent, so a retried or overlapping run is safe.
async fn purge_withdrawn(profile: config::Profile, settings: Settings) -> anyhow::Result<()> {
    let db = open_database(profile, &settings.database).await?;
    let repo = SeaOrmUserRepository::new(db);
    let avatars = AvatarService::new(repo.clone(), photo_store(&settings.storage)?);
    let users = UserService::new(repo, Argon2Hasher);
    user_adapters::ops::purge(&users, &avatars, settings.retention.withdrawn())
        .await
        .context("purging withdrawn members")?;
    Ok(())
}

/// `None` while file storage is off.
fn photo_store(storage: &StorageConfig) -> anyhow::Result<Option<StoredPhotos>> {
    if !storage.enabled {
        return Ok(None);
    }
    let store = storage.build().context("storage settings")?;
    Ok(Some(StoredPhotos(store)))
}

/// Records every member's snapshot again, then exits. Run it once when a
/// service starts keeping a copy of the members (docs/runbook.md).
async fn republish_members(profile: config::Profile, settings: Settings) -> anyhow::Result<()> {
    let db = open_database(profile, &settings.database).await?;
    let users = UserService::new(SeaOrmUserRepository::new(db), Argon2Hasher);
    let batches = users
        .republish_members()
        .await
        .context("republishing members")?;
    tracing::info!(
        batches,
        "member snapshots recorded; the relay publishes them"
    );
    Ok(())
}

/// Seals every TOTP secret that an older key sealed again with the current
/// key (`APP__AUTH__MFA__KEY_VERSION`), then exits. Run it after a rotation;
/// once it reports nothing left, remove the old key from
/// `APP__AUTH__MFA__PREVIOUS_KEYS` (docs/runbook.md 3-5i). Safe to run again.
async fn reencrypt_totp(profile: config::Profile, settings: Settings) -> anyhow::Result<()> {
    const BATCH: u64 = 100;
    let mfa = Mfa::from_config(&settings.auth.mfa).context("auth.mfa")?;
    let version = mfa
        .key_version()
        .context("auth.mfa is off: set APP__AUTH__MFA__ENABLED=true and its keys")?;
    let db = open_database(profile, &settings.database).await?;
    let users = UserService::new(SeaOrmUserRepository::new(db), Argon2Hasher);
    let (mut resealed, mut failed) = (0u64, 0u64);
    let mut after: Option<String> = None;
    loop {
        let batch = users
            .totp_sealed_with_other_keys(version, after.as_deref(), BATCH)
            .await
            .context("reading TOTP secrets")?;
        let Some((last, _)) = batch.last() else { break };
        after = Some(last.clone());
        for (id, old) in batch {
            let stored = user_auth::StoredTotp {
                sealed: old.sealed.clone(),
                key_version: old.key_version,
            };
            match mfa.reseal(&id, &stored) {
                Ok(new) => {
                    let new = user_application::StoredTotp {
                        sealed: new.sealed,
                        key_version: new.key_version,
                    };
                    if users
                        .reseal_totp(&id, &old, new)
                        .await
                        .context("storing a resealed TOTP secret")?
                    {
                        resealed += 1;
                    }
                }
                Err(e) => {
                    failed += 1;
                    tracing::error!(user_id = %id, key_version = old.key_version, error = %e, "TOTP secret not resealed");
                }
            }
        }
    }
    tracing::info!(
        resealed,
        failed,
        key_version = version,
        "TOTP secrets resealed"
    );
    anyhow::ensure!(
        failed == 0,
        "{failed} TOTP secrets were sealed with keys that are not configured; add them to APP__AUTH__MFA__PREVIOUS_KEYS and run again"
    );
    Ok(())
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
            include_str!("../../adapters/src/admin_http.rs"),
            include_str!("../../adapters/src/admin_terms_http.rs"),
            include_str!("../../adapters/src/avatar_http.rs"),
            include_str!("../../adapters/src/ops.rs"),
            include_str!("../../adapters/src/recovery_http.rs"),
            include_str!("../../adapters/src/password_reset_http.rs"),
            include_str!("../../adapters/src/email_verification_http.rs"),
            include_str!("../../adapters/src/push_http.rs"),
            include_str!("../../auth/src/http.rs"),
            include_str!("../../auth/src/oauth.rs"),
            include_str!("../../auth/src/mfa_http.rs"),
            include_str!("../../auth/src/local_http.rs"),
        ];
        blueprint_core::http::check_api_doc(&api_doc(), &sources, &["/.well-known/jwks.json"])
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
    fn mfa_is_off_in_every_profile_and_needs_a_key_when_on() {
        for profile in Profile::ALL {
            let s = load_for::<Settings>(&PROFILES, profile, Some(placeholder_secrets())).unwrap();
            assert!(
                !Mfa::from_config(&s.auth.mfa).unwrap().enabled(),
                "{profile}"
            );
        }
        let mut env = placeholder_secrets();
        env.insert("APP__AUTH__MFA__ENABLED".into(), "true".into());
        let s = load_for::<Settings>(&PROFILES, Profile::Fly, Some(env.clone())).unwrap();
        assert!(Mfa::from_config(&s.auth.mfa).is_err());
        env.insert(
            "APP__AUTH__MFA__ENCRYPTION_KEY".into(),
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
        );
        let s = load_for::<Settings>(&PROFILES, Profile::Fly, Some(env.clone())).unwrap();
        let mfa = Mfa::from_config(&s.auth.mfa).unwrap();
        assert_eq!(mfa.key_version(), Some(1), "version 1 unless set");
        env.insert("APP__AUTH__MFA__KEY_VERSION".into(), "2".into());
        env.insert(
            "APP__AUTH__MFA__PREVIOUS_KEYS".into(),
            "1:BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBA=".into(),
        );
        let s = load_for::<Settings>(&PROFILES, Profile::Fly, Some(env)).unwrap();
        assert_eq!(
            Mfa::from_config(&s.auth.mfa).unwrap().key_version(),
            Some(2)
        );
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
