//! Scratch databases for adapter tests, one per available backend.
//!
//! SQLite in memory is always included. PostgreSQL and MySQL join when
//! `TEST_POSTGRES_URL` / `TEST_MYSQL_URL` point at a server (CI starts both;
//! locally use `docker compose -f deploy/compose/dev.yml --profile mysql up -d`).
//! Each test gets a fresh schema (PostgreSQL) or database (MySQL) with the
//! real migration SQL of that backend applied, and drops it in
//! [`TestDb::cleanup`].

// Test support: a failed setup should stop the test at once.
#![allow(clippy::unwrap_used)]

use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection};

use crate::{DatabaseConfig, Migration, apply_migrations, connect};

/// The migration scripts of one service, per backend.
#[derive(Debug, Clone, Copy)]
pub struct Migrations {
    pub sqlite: &'static [Migration],
    pub postgresql: &'static [Migration],
    pub mysql: &'static [Migration],
}

pub struct TestDb {
    pub backend: &'static str,
    pub db: DatabaseConnection,
    drop_sql: Option<(DatabaseConnection, String)>,
}

impl TestDb {
    /// Drops the scratch schema or database. Skipped if the test panicked.
    pub async fn cleanup(self) {
        if let Some((admin, sql)) = self.drop_sql {
            drop(self.db);
            admin.execute_unprepared(&sql).await.unwrap();
        }
    }
}

/// Every available backend, each with `migrations` applied.
pub async fn databases(migrations: &Migrations) -> Vec<TestDb> {
    let mut out = vec![sqlite(migrations.sqlite).await];
    if let Ok(url) = std::env::var("TEST_POSTGRES_URL") {
        out.push(postgres(&url, migrations.postgresql).await);
    }
    if let Ok(url) = std::env::var("TEST_MYSQL_URL") {
        out.push(mysql(&url, migrations.mysql).await);
    }
    out
}

/// In-memory SQLite. One connection, because each connection to
/// `sqlite::memory:` would see its own empty database.
pub async fn sqlite(migrations: &[Migration]) -> TestDb {
    let db = connect(&DatabaseConfig::for_url("sqlite::memory:", 1))
        .await
        .unwrap();
    apply_migrations(&db, migrations).await.unwrap();
    TestDb {
        backend: "sqlite",
        db,
        drop_sql: None,
    }
}

fn scratch_name() -> String {
    format!("t_{}", uuid::Uuid::now_v7().simple())
}

async fn postgres(url: &str, migrations: &[Migration]) -> TestDb {
    let admin = connect(&DatabaseConfig::for_url(url, 1)).await.unwrap();
    let schema = scratch_name();
    admin
        .execute_unprepared(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    let mut opts = ConnectOptions::new(url.to_owned());
    opts.max_connections(2)
        .set_schema_search_path(schema.clone())
        .sqlx_logging(false);
    let db = Database::connect(opts).await.unwrap();
    apply_migrations(&db, migrations).await.unwrap();
    TestDb {
        backend: "postgresql",
        db,
        drop_sql: Some((admin, format!("DROP SCHEMA {schema} CASCADE"))),
    }
}

async fn mysql(url: &str, migrations: &[Migration]) -> TestDb {
    let admin = connect(&DatabaseConfig::for_url(url, 1)).await.unwrap();
    let name = scratch_name();
    admin
        .execute_unprepared(&format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let db = connect(&DatabaseConfig::for_url(with_database(url, &name), 2))
        .await
        .unwrap();
    apply_migrations(&db, migrations).await.unwrap();
    TestDb {
        backend: "mysql",
        db,
        drop_sql: Some((admin, format!("DROP DATABASE {name}"))),
    }
}

/// Replaces the database name in `mysql://user:pw@host:port/db?params`.
fn with_database(url: &str, name: &str) -> String {
    let (base, query) = url
        .split_once('?')
        .map_or((url, None), |(b, q)| (b, Some(q)));
    let scheme_end = base.find("://").map_or(0, |i| i + 3);
    let host_part = match base[scheme_end..].find('/') {
        Some(i) => &base[..scheme_end + i],
        None => base,
    };
    match query {
        Some(q) => format!("{host_part}/{name}?{q}"),
        None => format!("{host_part}/{name}"),
    }
}

#[cfg(test)]
mod tests {
    use super::with_database;

    #[test]
    fn replaces_or_adds_the_database_name() {
        assert_eq!(
            with_database("mysql://u:p@h:3306/old?ssl-mode=disabled", "t_1"),
            "mysql://u:p@h:3306/t_1?ssl-mode=disabled"
        );
        assert_eq!(with_database("mysql://u:p@h", "t_1"), "mysql://u:p@h/t_1");
    }
}
