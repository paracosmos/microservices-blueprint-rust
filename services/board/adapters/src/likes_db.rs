//! SeaORM implementation of [`LikeStore`]: a like row and its post's
//! `like_count` change in one transaction. The count is changed by an atomic
//! `like_count = like_count ± 1`, never read and written back.
//!
//! On PostgreSQL each like waits at most [`LOCK_TIMEOUT_MS`] for the post
//! row; a busy row answers [`AppError::Busy`] and counts in
//! [`LOCK_TIMEOUTS`]. MySQL and SQLite have no such limit.

use board_application::AppError;
use board_application::commands::{LikeOutcome, LikeStore};
use sea_orm::entity::prelude::*;
use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend, QueryOrder, QuerySelect,
    RuntimeErr, Statement, TransactionTrait,
};

use crate::tables::{post_likes, posts, visible, visible_posts};

/// Longest wait for the post row's lock in a like or unlike.
pub const LOCK_TIMEOUT_MS: u32 = 500;
/// Counter of likes and unlikes refused because the post row stayed locked.
pub const LOCK_TIMEOUTS: &str = "board_like_lock_timeouts_total";

/// PostgreSQL's SQLSTATE for `lock_timeout`.
const LOCK_NOT_AVAILABLE: &str = "55P03";

#[derive(Clone)]
pub struct SeaOrmLikeStore {
    db: DatabaseConnection,
}

impl SeaOrmLikeStore {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// A transaction that waits at most [`LOCK_TIMEOUT_MS`] for a lock.
    async fn begin(&self) -> Result<DatabaseTransaction, DbErr> {
        let txn = self.db.begin().await?;
        if txn.get_database_backend() == DbBackend::Postgres {
            txn.execute_unprepared(&format!("SET LOCAL lock_timeout = '{LOCK_TIMEOUT_MS}ms'"))
                .await?;
        }
        Ok(txn)
    }

    async fn like_in(&self, post_id: &str, user_id: &str) -> Result<LikeOutcome, DbErr> {
        let txn = self.begin().await?;
        // InnoDB's foreign key check share-locks the post, and two likes that
        // both hold it deadlock on the count update; lock it first instead.
        if txn.get_database_backend() == DbBackend::MySql && !lock_visible(&txn, post_id).await? {
            txn.rollback().await?;
            return Ok(LikeOutcome::NotFound);
        }
        let inserted = insert_like(&txn, post_id, user_id).await?;
        let outcome = if inserted {
            let counted = posts::Entity::update_many()
                .col_expr(
                    posts::Column::LikeCount,
                    Expr::col(posts::Column::LikeCount).add(1),
                )
                .filter(posts::Column::Id.eq(post_id))
                .filter(visible())
                .exec(&txn)
                .await?;
            if counted.rows_affected == 0 {
                txn.rollback().await?;
                return Ok(LikeOutcome::NotFound);
            }
            LikeOutcome::Changed
        } else {
            unchanged_or_missing(&txn, post_id).await?
        };
        txn.commit().await?;
        Ok(outcome)
    }

    async fn unlike_in(&self, post_id: &str, user_id: &str) -> Result<LikeOutcome, DbErr> {
        let txn = self.begin().await?;
        let outcome = if remove_like(&txn, post_id, user_id).await? {
            LikeOutcome::Changed
        } else {
            unchanged_or_missing(&txn, post_id).await?
        };
        txn.commit().await?;
        Ok(outcome)
    }
}

/// Adds the like unless it is there. Returns whether it added it.
async fn insert_like<C: ConnectionTrait>(
    conn: &C,
    post_id: &str,
    user_id: &str,
) -> Result<bool, DbErr> {
    let backend = conn.get_database_backend();
    let values = [post_id.into(), user_id.into(), blueprint_db::now().into()];
    let sql = match backend {
        DbBackend::Postgres => {
            "INSERT INTO post_likes (post_id, user_id, created_at) VALUES ($1, $2, $3) \
             ON CONFLICT DO NOTHING RETURNING post_id"
        }
        DbBackend::Sqlite => {
            "INSERT INTO post_likes (post_id, user_id, created_at) VALUES (?, ?, ?) \
             ON CONFLICT DO NOTHING RETURNING post_id"
        }
        // No RETURNING; the caller has locked the post, so only a duplicate
        // is ignored.
        _ => {
            let stmt = Statement::from_sql_and_values(
                backend,
                "INSERT IGNORE INTO post_likes (post_id, user_id, created_at) VALUES (?, ?, ?)",
                values,
            );
            return Ok(conn.execute_raw(stmt).await?.rows_affected() == 1);
        }
    };
    let stmt = Statement::from_sql_and_values(backend, sql, values);
    Ok(conn.query_one_raw(stmt).await?.is_some())
}

/// Removes the like and uncounts it. Returns whether there was one.
async fn remove_like<C: ConnectionTrait>(
    conn: &C,
    post_id: &str,
    user_id: &str,
) -> Result<bool, DbErr> {
    let removed = post_likes::Entity::delete_many()
        .filter(post_likes::Column::PostId.eq(post_id))
        .filter(post_likes::Column::UserId.eq(user_id))
        .exec(conn)
        .await?;
    if removed.rows_affected == 0 {
        return Ok(false);
    }
    // Also on a hidden or deleted post, so the count stays the number of rows.
    posts::Entity::update_many()
        .col_expr(
            posts::Column::LikeCount,
            Expr::col(posts::Column::LikeCount).sub(1),
        )
        .filter(posts::Column::Id.eq(post_id))
        .filter(posts::Column::LikeCount.gt(0))
        .exec(conn)
        .await?;
    Ok(true)
}

/// Locks the post for the rest of the transaction. Returns whether it is visible.
async fn lock_visible<C: ConnectionTrait>(conn: &C, post_id: &str) -> Result<bool, DbErr> {
    let found: Option<String> = visible_posts()
        .select_only()
        .column(posts::Column::Id)
        .filter(posts::Column::Id.eq(post_id))
        .lock_exclusive()
        .into_tuple()
        .one(conn)
        .await?;
    Ok(found.is_some())
}

async fn unchanged_or_missing<C: ConnectionTrait>(
    conn: &C,
    post_id: &str,
) -> Result<LikeOutcome, DbErr> {
    let found: Option<String> = visible_posts()
        .select_only()
        .column(posts::Column::Id)
        .filter(posts::Column::Id.eq(post_id))
        .into_tuple()
        .one(conn)
        .await?;
    Ok(if found.is_some() {
        LikeOutcome::Unchanged
    } else {
        LikeOutcome::NotFound
    })
}

fn sqlstate(e: &DbErr) -> Option<String> {
    match e {
        DbErr::Exec(RuntimeErr::SqlxError(s)) | DbErr::Query(RuntimeErr::SqlxError(s)) => s
            .as_database_error()
            .and_then(|d| d.code())
            .map(|c| c.into_owned()),
        _ => None,
    }
}

/// A busy row is [`AppError::Busy`]; a post id no row has is not found.
fn like_error(e: DbErr) -> Result<LikeOutcome, AppError> {
    if sqlstate(&e).as_deref() == Some(LOCK_NOT_AVAILABLE) {
        metrics::counter!(LOCK_TIMEOUTS).increment(1);
        tracing::debug!("like refused: the post row is locked");
        return Err(AppError::Busy);
    }
    if matches!(e.sql_err(), Some(SqlErr::ForeignKeyConstraintViolation(_))) {
        return Ok(LikeOutcome::NotFound);
    }
    Err(AppError::Infra(e.to_string()))
}

impl LikeStore for SeaOrmLikeStore {
    async fn like(&self, post_id: &str, user_id: &str) -> Result<LikeOutcome, AppError> {
        self.like_in(post_id, user_id).await.or_else(like_error)
    }

    async fn unlike(&self, post_id: &str, user_id: &str) -> Result<LikeOutcome, AppError> {
        self.unlike_in(post_id, user_id).await.or_else(like_error)
    }

    /// One short transaction per like. A like already gone is not uncounted
    /// again, so a repeated cleanup is harmless.
    async fn forget_member(&self, user_id: &str) -> Result<u64, AppError> {
        let infra = |e: DbErr| AppError::Infra(e.to_string());
        let post_ids: Vec<String> = post_likes::Entity::find()
            .select_only()
            .column(post_likes::Column::PostId)
            .filter(post_likes::Column::UserId.eq(user_id))
            .order_by_asc(post_likes::Column::PostId)
            .into_tuple()
            .all(&self.db)
            .await
            .map_err(infra)?;
        let mut removed = 0;
        for post_id in post_ids {
            let txn = self.db.begin().await.map_err(infra)?;
            if remove_like(&txn, &post_id, user_id).await.map_err(infra)? {
                removed += 1;
            }
            txn.commit().await.map_err(infra)?;
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use sea_orm::{ActiveValue::Set, ConnectOptions, Database, FromQueryResult};

    use super::*;
    use crate::db::testing;

    async fn post(db: &DatabaseConnection, id: &str) {
        let now = blueprint_db::now();
        posts::ActiveModel {
            id: Set(id.into()),
            author_id: Set("author".into()),
            title: Set("t".into()),
            content: Set("c".into()),
            created_at: Set(now),
            updated_at: Set(now),
            hidden_at: Set(None),
            deleted_at: Set(None),
            like_count: Set(0),
        }
        .insert(db)
        .await
        .unwrap();
    }

    async fn row(db: &DatabaseConnection, id: &str) -> posts::Model {
        posts::Entity::find_by_id(id)
            .one(db)
            .await
            .unwrap()
            .unwrap()
    }

    async fn count(db: &DatabaseConnection, id: &str) -> i64 {
        row(db, id).await.like_count
    }

    async fn likes(db: &DatabaseConnection) -> u64 {
        post_likes::Entity::find().count(db).await.unwrap()
    }

    async fn set(db: &DatabaseConnection, id: &str, column: posts::Column) {
        posts::Entity::update_many()
            .col_expr(column, Expr::value(Some(blueprint_db::now())))
            .filter(posts::Column::Id.eq(id))
            .exec(db)
            .await
            .unwrap();
    }

    #[derive(FromQueryResult)]
    struct Count {
        n: i64,
    }

    async fn outbox_rows(db: &DatabaseConnection) -> i64 {
        let sql = "SELECT COUNT(*) AS n FROM outbox_events";
        Count::find_by_statement(Statement::from_string(db.get_database_backend(), sql))
            .one(db)
            .await
            .unwrap()
            .unwrap()
            .n
    }

    #[tokio::test]
    async fn likes_are_counted_once_and_only_on_visible_posts() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            likes_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn likes_on(db: DatabaseConnection) {
        use LikeOutcome::{Changed, NotFound, Unchanged};
        // given
        let store = SeaOrmLikeStore::new(db.clone());
        for id in ["p1", "hidden", "deleted"] {
            post(&db, id).await;
        }
        let before = row(&db, "p1").await;
        let events = outbox_rows(&db).await;
        // when / then: idempotent both ways
        assert_eq!(store.like("p1", "u1").await.unwrap(), Changed);
        assert_eq!(store.like("p1", "u1").await.unwrap(), Unchanged);
        assert_eq!(store.like("p1", "u2").await.unwrap(), Changed);
        assert_eq!(count(&db, "p1").await, 2);
        assert_eq!(store.unlike("p1", "u2").await.unwrap(), Changed);
        assert_eq!(store.unlike("p1", "u2").await.unwrap(), Unchanged);
        assert_eq!(store.unlike("p1", "u3").await.unwrap(), Unchanged);
        assert_eq!(count(&db, "p1").await, 1);
        // a like is not a post change: no outbox event, no new updated_at
        assert_eq!(outbox_rows(&db).await, events);
        assert_eq!(row(&db, "p1").await.updated_at, before.updated_at);

        // a liked post hidden since can still be unliked, and its count follows
        store.like("hidden", "u1").await.unwrap();
        set(&db, "hidden", posts::Column::HiddenAt).await;
        set(&db, "deleted", posts::Column::DeletedAt).await;
        assert_eq!(store.like("hidden", "u2").await.unwrap(), NotFound);
        assert_eq!(store.unlike("hidden", "u1").await.unwrap(), Changed);
        assert_eq!(store.unlike("hidden", "u1").await.unwrap(), NotFound);
        assert_eq!(count(&db, "hidden").await, 0);
        assert_eq!(store.like("deleted", "u1").await.unwrap(), NotFound);
        assert_eq!(count(&db, "deleted").await, 0);
        // no such post: the foreign key (MySQL: the post lock) ends in not found
        assert_eq!(store.like("missing", "u1").await.unwrap(), NotFound);
        assert_eq!(store.unlike("missing", "u1").await.unwrap(), NotFound);
        assert_eq!(likes(&db).await, 1);
    }

    #[tokio::test]
    async fn a_purged_member_loses_every_like_once() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            forget_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn forget_on(db: DatabaseConnection) {
        // given
        let store = SeaOrmLikeStore::new(db.clone());
        for id in ["p1", "p2"] {
            post(&db, id).await;
            store.like(id, "gone").await.unwrap();
        }
        store.like("p1", "stays").await.unwrap();
        set(&db, "p2", posts::Column::HiddenAt).await;
        // when
        let removed = store.forget_member("gone").await.unwrap();
        let again = store.forget_member("gone").await.unwrap();
        // then
        assert_eq!((removed, again), (2, 0));
        assert_eq!(count(&db, "p1").await, 1);
        assert_eq!(count(&db, "p2").await, 0);
        assert_eq!(likes(&db).await, 1);
    }

    /// The scratch PostgreSQL database, if there is one.
    async fn postgres() -> Option<blueprint_db::testing::TestDb> {
        let mut found = None;
        for t in testing::databases().await {
            if t.backend == "postgresql" {
                found = Some(t);
            } else {
                t.cleanup().await;
            }
        }
        found
    }

    #[derive(FromQueryResult)]
    struct Name {
        s: String,
    }

    async fn name(db: &DatabaseConnection, sql: &str) -> String {
        Name::find_by_statement(Statement::from_string(db.get_database_backend(), sql))
            .one(db)
            .await
            .unwrap()
            .unwrap()
            .s
    }

    /// Another pool on the same scratch schema or database, with room for
    /// `n` connections.
    async fn pool(db: &DatabaseConnection, n: u32) -> DatabaseConnection {
        let mut opts = if db.get_database_backend() == DbBackend::MySql {
            let database = name(db, "SELECT DATABASE() AS s").await;
            let url = std::env::var("TEST_MYSQL_URL").unwrap();
            let (base, query) = url.split_once('?').unwrap_or((&url, ""));
            let host = &base[..base.rfind('/').unwrap()];
            let url = if query.is_empty() {
                format!("{host}/{database}")
            } else {
                format!("{host}/{database}?{query}")
            };
            ConnectOptions::new(url)
        } else {
            let schema = name(db, "SELECT current_schema() AS s").await;
            let mut opts = ConnectOptions::new(std::env::var("TEST_POSTGRES_URL").unwrap());
            opts.set_schema_search_path(schema);
            opts
        };
        opts.max_connections(n).sqlx_logging(false);
        Database::connect(opts).await.unwrap()
    }

    #[tokio::test]
    async fn concurrent_likes_are_all_counted() {
        for t in testing::databases().await {
            // One in-memory connection: nothing runs at once.
            if t.backend == "sqlite" {
                continue;
            }
            eprintln!("backend: {}", t.backend);
            concurrent_on(&t.db).await;
            t.cleanup().await;
        }
    }

    async fn concurrent_on(scratch: &DatabaseConnection) {
        // given
        post(scratch, "p1").await;
        let db = pool(scratch, 10).await;
        let store = SeaOrmLikeStore::new(db.clone());
        // when: ten members at once, and one member five times at once
        let mut tasks = Vec::new();
        for user in (0..10)
            .map(|i| format!("u{i}"))
            .chain((0..5).map(|_| "same".to_string()))
        {
            let store = store.clone();
            tasks.push(tokio::spawn(async move { store.like("p1", &user).await }));
        }
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        // then
        assert_eq!(count(&db, "p1").await, 11);
        assert_eq!(likes(&db).await, 11);
    }

    #[tokio::test]
    async fn a_locked_post_answers_busy_and_is_counted_on_postgresql() {
        let Some(t) = postgres().await else {
            eprintln!("skipped: TEST_POSTGRES_URL is not set");
            return;
        };
        // given: another transaction holds the post row
        post(&t.db, "p1").await;
        let db = pool(&t.db, 2).await;
        let metrics = blueprint_core::metrics::install();
        let timeouts = || {
            metrics
                .render()
                .lines()
                .find_map(|l| {
                    l.strip_prefix(&format!("{LOCK_TIMEOUTS} "))
                        .map(str::to_owned)
                })
                .map_or(0.0, |v| v.parse::<f64>().unwrap())
        };
        let before = timeouts();
        let holder = db.begin().await.unwrap();
        holder
            .execute_unprepared("SELECT id FROM posts WHERE id = 'p1' FOR UPDATE")
            .await
            .unwrap();
        // when
        let started = std::time::Instant::now();
        let refused = SeaOrmLikeStore::new(db.clone()).like("p1", "u1").await;
        // then
        assert!(matches!(refused, Err(AppError::Busy)), "{refused:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(timeouts(), before + 1.0);
        holder.rollback().await.unwrap();
        assert_eq!(count(&db, "p1").await, 0);
        assert_eq!(likes(&db).await, 0);
        drop(db);
        t.cleanup().await;
    }
}
