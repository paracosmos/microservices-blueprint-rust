//! Database connection setup.
//!
//! Supported databases: PostgreSQL, MySQL, and SQLite (local development and
//! tests). The URL scheme picks the driver: `postgres://`, `mysql://`,
//! `sqlite:`. Oracle is out of scope because no open-source Rust ORM
//! supports it.
//!
//! Schema changes are applied by the Flyway CLI before the service starts,
//! never by the service itself. The one exception is the local SQLite
//! fallback ([`DatabaseConfig::sqlite_fallback`]), which applies the SQLite
//! migrations it embeds so `cargo run` works without any database.

use std::path::Path;
use std::time::Duration;

use blueprint_core::config::Profile;
use blueprint_core::secret::Secret;
use blueprint_query::Direction;
use sea_orm::sqlx::{AssertSqlSafe, Executor};
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbErr, Order, Statement,
    TransactionTrait,
};
use serde::Deserialize;
use time::OffsetDateTime;

pub mod audit;
pub mod outbox;
pub mod search;
#[cfg(feature = "testing")]
pub mod testing;

/// The SQL order of a list's sort direction.
pub fn order(direction: Direction) -> Order {
    match direction {
        Direction::Asc => Order::Asc,
        Direction::Desc => Order::Desc,
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct DatabaseConfig {
    /// Carries credentials, so it comes from a secret outside `local`.
    #[serde(default)]
    pub url: Option<Secret<String>>,
    /// Keep it small (2 to 5) on the Supabase free plan: the session-mode
    /// pooler (port 5432) gives each client a real server connection.
    pub max_connections: u32,
    #[serde(default = "default_connect_timeout_secs")]
    pub connect_timeout_secs: u64,
    /// Cap on one statement, set on every new connection; 0 turns it off.
    /// PostgreSQL `statement_timeout`, MySQL `max_execution_time` (SELECT only); SQLite has none.
    #[serde(default = "default_statement_timeout_ms")]
    pub statement_timeout_ms: u64,
    /// SQLite file used when `url` is not set. Honoured in the `local`
    /// profile only; elsewhere a missing `url` stops the service.
    #[serde(default)]
    pub sqlite_fallback: Option<String>,
}

fn default_connect_timeout_secs() -> u64 {
    5
}

fn default_statement_timeout_ms() -> u64 {
    10_000
}

impl DatabaseConfig {
    /// Config for an explicit URL, as tests and tools use it.
    pub fn for_url(url: impl Into<String>, max_connections: u32) -> Self {
        Self {
            url: Some(Secret::new(url.into())),
            max_connections,
            connect_timeout_secs: default_connect_timeout_secs(),
            statement_timeout_ms: default_statement_timeout_ms(),
            sqlite_fallback: None,
        }
    }

    /// Decides which database to open, without connecting. Call it before
    /// opening any connection so a bad setting fails fast.
    pub fn target(&self, profile: Profile) -> Result<Target, ConfigError> {
        match (&self.url, &self.sqlite_fallback) {
            (Some(url), _) if !url.expose().is_empty() => Ok(Target::Url(url.clone())),
            (_, Some(path)) if profile == Profile::Local => {
                Ok(Target::SqliteFallback(path.clone()))
            }
            (_, Some(_)) => Err(ConfigError::FallbackOutsideLocal(profile)),
            _ => Err(ConfigError::MissingUrl(profile)),
        }
    }
}

/// The database a service will use.
#[derive(Debug, Clone)]
pub enum Target {
    Url(Secret<String>),
    /// Local-only SQLite file, created on first use.
    SqliteFallback(String),
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("APP__DATABASE__URL is required for profile {0}")]
    MissingUrl(Profile),
    #[error(
        "database.sqlite_fallback is for the local profile only; set APP__DATABASE__URL for profile {0}"
    )]
    FallbackOutsideLocal(Profile),
}

/// One versioned SQL script, applied in `version` order.
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: u32,
    pub sql: &'static str,
}

/// Opens a connection pool.
pub async fn connect(cfg: &DatabaseConfig) -> Result<DatabaseConnection, DbErr> {
    let url = cfg
        .url
        .as_ref()
        .ok_or_else(|| DbErr::Custom("database.url is not set".into()))?;
    open(url.expose(), cfg).await
}

/// Opens the database chosen by [`DatabaseConfig::target`]. The SQLite
/// fallback also gets `sqlite_migrations` applied, because no Flyway step
/// runs before it.
pub async fn connect_target(
    target: &Target,
    cfg: &DatabaseConfig,
    sqlite_migrations: &[Migration],
) -> Result<DatabaseConnection, DbErr> {
    match target {
        Target::Url(url) => open(url.expose(), cfg).await,
        Target::SqliteFallback(path) => {
            if let Some(dir) = Path::new(path)
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
            {
                std::fs::create_dir_all(dir).map_err(|e| DbErr::Custom(e.to_string()))?;
            }
            let db = open(&format!("sqlite://{path}?mode=rwc"), cfg).await?;
            apply_migrations(&db, sqlite_migrations).await?;
            Ok(db)
        }
    }
}

async fn open(url: &str, cfg: &DatabaseConfig) -> Result<DatabaseConnection, DbErr> {
    let mut opts = ConnectOptions::new(url.to_owned());
    opts.max_connections(cfg.max_connections)
        .connect_timeout(Duration::from_secs(cfg.connect_timeout_secs))
        // SQL logging would print bound values, which can be personal data.
        .sqlx_logging(false);
    let ms = cfg.statement_timeout_ms;
    opts.map_sqlx_postgres_pool_opts(move |pool| {
        pool.after_connect(move |conn, _| {
            let sql = AssertSqlSafe(format!("SET statement_timeout = {ms}"));
            Box::pin(async move { Executor::execute(conn, sql).await.map(|_| ()) })
        })
    })
    .map_sqlx_mysql_pool_opts(move |pool| {
        pool.after_connect(move |conn, _| {
            let sql = AssertSqlSafe(format!("SET SESSION max_execution_time = {ms}"));
            Box::pin(async move { Executor::execute(conn, sql).await.map(|_| ()) })
        })
    });
    Database::connect(opts).await
}

/// Applies the migrations newer than the recorded version, each in its own
/// transaction, and records them in `embedded_schema_history`.
///
/// For the SQLite fallback and tests only. Real databases are migrated by
/// Flyway, which keeps its own history table.
pub async fn apply_migrations(
    db: &DatabaseConnection,
    migrations: &[Migration],
) -> Result<(), DbErr> {
    db.execute_unprepared(
        "CREATE TABLE IF NOT EXISTS embedded_schema_history \
         (version BIGINT PRIMARY KEY, applied_at VARCHAR(40) NOT NULL)",
    )
    .await?;
    let backend = db.get_database_backend();
    let current: i64 = db
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT COALESCE(MAX(version), 0) AS v FROM embedded_schema_history",
        ))
        .await?
        .map(|row| row.try_get::<i64>("", "v"))
        .transpose()?
        .unwrap_or(0);
    let mut pending: Vec<_> = migrations
        .iter()
        .filter(|m| i64::from(m.version) > current)
        .collect();
    pending.sort_by_key(|m| m.version);
    for m in pending {
        let txn = db.begin().await?;
        txn.execute_unprepared(m.sql).await?;
        txn.execute_raw(Statement::from_sql_and_values(
            backend,
            match backend {
                sea_orm::DatabaseBackend::Postgres => {
                    "INSERT INTO embedded_schema_history (version, applied_at) VALUES ($1, $2)"
                }
                _ => "INSERT INTO embedded_schema_history (version, applied_at) VALUES (?, ?)",
            },
            [
                i64::from(m.version).into(),
                now().unix_timestamp().to_string().into(),
            ],
        ))
        .await?;
        txn.commit().await?;
    }
    Ok(())
}

/// Current time truncated to whole seconds. Use it for every stored
/// timestamp.
///
/// SQLite stores timestamps as RFC 3339 text and compares them as text.
/// Fractional seconds make that comparison wrong (`...:58Z` sorts after
/// `...:58.5Z`), so all databases keep second precision and ties are broken
/// by the UUIDv7 id, which is time-ordered.
pub fn now() -> OffsetDateTime {
    truncate(OffsetDateTime::now_utc())
}

/// Drops the sub-second part.
pub fn truncate(t: OffsetDateTime) -> OffsetDateTime {
    t.replace_nanosecond(0).unwrap_or(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    const V1: Migration = Migration {
        version: 1,
        sql: "CREATE TABLE t (id TEXT PRIMARY KEY);",
    };
    const V2: Migration = Migration {
        version: 2,
        sql: "ALTER TABLE t ADD COLUMN name TEXT;",
    };

    #[tokio::test]
    async fn connects_to_in_memory_sqlite() {
        let db = connect(&DatabaseConfig::for_url("sqlite::memory:", 1))
            .await
            .unwrap();
        db.execute_unprepared("SELECT 1").await.unwrap();
    }

    #[tokio::test]
    async fn migrations_apply_once_and_in_order() {
        let db = connect(&DatabaseConfig::for_url("sqlite::memory:", 1))
            .await
            .unwrap();
        apply_migrations(&db, &[V2, V1]).await.unwrap();
        apply_migrations(&db, &[V1, V2]).await.unwrap();
        db.execute_unprepared("INSERT INTO t (id, name) VALUES ('a', 'b')")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn every_connection_gets_the_statement_timeout() {
        let checks = [
            ("TEST_POSTGRES_URL", "SHOW statement_timeout", "1234ms"),
            (
                "TEST_MYSQL_URL",
                "SELECT CAST(@@max_execution_time AS CHAR)",
                "1234",
            ),
        ];
        for (env, sql, want) in checks {
            let Ok(url) = std::env::var(env) else {
                continue;
            };
            let cfg = DatabaseConfig {
                statement_timeout_ms: 1234,
                ..DatabaseConfig::for_url(url, 2)
            };
            let db = connect(&cfg).await.unwrap();
            let row = db
                .query_one_raw(Statement::from_string(db.get_database_backend(), sql))
                .await
                .unwrap()
                .unwrap();
            let got: String = row.try_get_by_index(0).unwrap();
            assert_eq!(got, want, "{env}");
        }
    }

    fn config(url: Option<&str>, fallback: Option<&str>) -> DatabaseConfig {
        DatabaseConfig {
            url: url.map(|u| Secret::new(u.to_string())),
            max_connections: 1,
            connect_timeout_secs: 5,
            statement_timeout_ms: 10_000,
            sqlite_fallback: fallback.map(str::to_string),
        }
    }

    #[test]
    fn url_wins_and_fallback_is_local_only() {
        let both = config(Some("postgres://x"), Some(".data/x.sqlite"));
        assert!(matches!(both.target(Profile::Fly), Ok(Target::Url(_))));

        let fallback = config(None, Some(".data/x.sqlite"));
        assert!(matches!(
            fallback.target(Profile::Local),
            Ok(Target::SqliteFallback(_))
        ));
        assert!(matches!(
            fallback.target(Profile::Fly),
            Err(ConfigError::FallbackOutsideLocal(Profile::Fly))
        ));
        assert!(matches!(
            config(Some(""), None).target(Profile::K8s),
            Err(ConfigError::MissingUrl(Profile::K8s))
        ));
    }

    #[tokio::test]
    async fn fallback_creates_the_file_and_its_schema() {
        let dir = std::env::temp_dir().join(format!("bp-db-{}", std::process::id()));
        let path = dir.join("svc.sqlite").to_string_lossy().into_owned();
        let cfg = config(None, Some(&path));
        let target = cfg.target(Profile::Local).unwrap();
        let db = connect_target(&target, &cfg, &[V1]).await.unwrap();
        db.execute_unprepared("INSERT INTO t (id) VALUES ('a')")
            .await
            .unwrap();
        drop(db);
        let db = connect_target(&target, &cfg, &[V1]).await.unwrap();
        db.execute_unprepared("SELECT id FROM t").await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
}
