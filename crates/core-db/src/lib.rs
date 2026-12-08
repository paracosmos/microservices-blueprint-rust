//! Database connection setup.
//!
//! Supported databases: PostgreSQL, MySQL, and SQLite (local development and
//! tests). The URL scheme picks the driver: `postgres://`, `mysql://`,
//! `sqlite:`. Oracle is out of scope because no open-source Rust ORM
//! supports it.
//!
//! Schema changes are applied by the Flyway CLI before the service starts,
//! never by the service itself.

use std::time::Duration;

use blueprint_core::secret::Secret;
use sea_orm::{ConnectOptions, Database, DatabaseConnection, DbErr};
use serde::Deserialize;
use time::OffsetDateTime;

#[derive(Debug, Clone, Deserialize)]
pub struct DatabaseConfig {
    /// Carries credentials, so it comes from a secret outside `local`.
    pub url: Secret<String>,
    /// Keep it small (2 to 5) on the Supabase free plan: the session-mode
    /// pooler (port 5432) gives each client a real server connection.
    pub max_connections: u32,
    #[serde(default = "default_connect_timeout_secs")]
    pub connect_timeout_secs: u64,
}

fn default_connect_timeout_secs() -> u64 {
    5
}

/// Opens a connection pool.
pub async fn connect(cfg: &DatabaseConfig) -> Result<DatabaseConnection, DbErr> {
    let mut opts = ConnectOptions::new(cfg.url.expose().clone());
    opts.max_connections(cfg.max_connections)
        .connect_timeout(Duration::from_secs(cfg.connect_timeout_secs))
        // SQL logging would print bound values, which can be personal data.
        .sqlx_logging(false);
    Database::connect(opts).await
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
    use sea_orm::ConnectionTrait;

    #[tokio::test]
    async fn connects_to_in_memory_sqlite() {
        let cfg = DatabaseConfig {
            url: Secret::new("sqlite::memory:".to_string()),
            max_connections: 1,
            connect_timeout_secs: 5,
        };
        let db = connect(&cfg).await.unwrap();
        db.execute_unprepared("SELECT 1").await.unwrap();
    }
}
