//! SeaORM implementation of the command-side port (the write model). The
//! tables are in [`crate::tables`]; the query side reads them in
//! [`crate::read_db`].

use blueprint_db::outbox::{self, NewOutboxEvent};
use board_application::commands::{BoardEventFactory, NewComment, PostStore};
use board_application::{InfraError, OutboxEvent};
use board_domain::{Comment, CommentBody, Content, Post, Title};
use sea_orm::entity::prelude::*;
use sea_orm::{
    ActiveValue::Set, ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend,
    QuerySelect, RuntimeErr, TransactionTrait,
};

use crate::tables::{active_comments, comments, infra, ms, posts, visible, visible_posts};

/// Appends `event` to the outbox inside the caller's transaction.
pub(crate) async fn append_event<C: ConnectionTrait>(
    conn: &C,
    event: OutboxEvent,
) -> Result<(), InfraError> {
    let event = NewOutboxEvent {
        id: event.id,
        event_type: event.event_type,
        body: event.body,
    };
    outbox::append(conn, event).await.map_err(infra)
}

fn to_post(m: posts::Model) -> Result<Post, InfraError> {
    Ok(Post {
        id: m.id,
        author_id: m.author_id,
        title: Title::parse(&m.title).map_err(|e| InfraError(e.to_string()))?,
        content: Content::parse(&m.content).map_err(|e| InfraError(e.to_string()))?,
        created_at_ms: ms(m.created_at),
    })
}

fn to_comment(m: comments::Model) -> Result<Comment, InfraError> {
    Ok(Comment {
        id: m.id,
        post_id: m.post_id,
        author_id: m.author_id,
        body: CommentBody::parse(&m.body).map_err(|e| InfraError(e.to_string()))?,
        created_at_ms: ms(m.created_at),
    })
}

/// Longest wait on PostgreSQL for a post row's lock in [`begin_bounded`].
pub const LOCK_TIMEOUT_MS: u32 = 500;

/// PostgreSQL's SQLSTATE for `lock_timeout`.
const LOCK_NOT_AVAILABLE: &str = "55P03";

/// A transaction that waits at most [`LOCK_TIMEOUT_MS`] for a lock on
/// PostgreSQL; the other databases keep their own limit.
pub(crate) async fn begin_bounded(db: &DatabaseConnection) -> Result<DatabaseTransaction, DbErr> {
    let txn = db.begin().await?;
    if txn.get_database_backend() == DbBackend::Postgres {
        txn.execute_unprepared(&format!("SET LOCAL lock_timeout = '{LOCK_TIMEOUT_MS}ms'"))
            .await?;
    }
    Ok(txn)
}

/// Whether [`begin_bounded`]'s limit ended the statement.
pub(crate) fn lock_timed_out(e: &DbErr) -> bool {
    let (DbErr::Exec(RuntimeErr::SqlxError(s)) | DbErr::Query(RuntimeErr::SqlxError(s))) = e else {
        return false;
    };
    let code = s.as_database_error().and_then(|d| d.code());
    code.as_deref() == Some(LOCK_NOT_AVAILABLE)
}

#[derive(Clone)]
pub struct SeaOrmPostStore {
    db: DatabaseConnection,
}

impl SeaOrmPostStore {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

impl PostStore for SeaOrmPostStore {
    async fn load_post(&self, id: &str) -> Result<Option<Post>, InfraError> {
        visible_posts()
            .filter(posts::Column::Id.eq(id))
            .one(&self.db)
            .await
            .map_err(infra)?
            .map(to_post)
            .transpose()
    }

    async fn insert_post<F: BoardEventFactory>(
        &self,
        author_id: &str,
        title: Title,
        content: Content,
        events: &F,
    ) -> Result<String, InfraError> {
        let now = blueprint_db::now();
        let txn = self.db.begin().await.map_err(infra)?;
        let m = posts::ActiveModel {
            id: Set(uuid::Uuid::now_v7().to_string()),
            author_id: Set(author_id.to_string()),
            title: Set(title.as_str().to_string()),
            content: Set(content.as_str().to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            hidden_at: Set(None),
            deleted_at: Set(None),
            like_count: Set(0),
        }
        .insert(&txn)
        .await
        .map_err(infra)?;
        append_event(&txn, events.post_changed(&m.id)).await?;
        txn.commit().await.map_err(infra)?;
        Ok(m.id)
    }

    async fn update_post<F: BoardEventFactory>(
        &self,
        id: &str,
        title: &Title,
        content: &Content,
        events: &F,
    ) -> Result<bool, InfraError> {
        let txn = self.db.begin().await.map_err(infra)?;
        let res = posts::Entity::update_many()
            .col_expr(posts::Column::Title, Expr::value(title.as_str()))
            .col_expr(posts::Column::Content, Expr::value(content.as_str()))
            .col_expr(posts::Column::UpdatedAt, Expr::value(blueprint_db::now()))
            .filter(posts::Column::Id.eq(id))
            .filter(visible())
            .exec(&txn)
            .await
            .map_err(infra)?;
        commit_with_change(txn, res.rows_affected > 0, id, events).await
    }

    async fn soft_delete_post<F: BoardEventFactory>(
        &self,
        id: &str,
        events: &F,
    ) -> Result<bool, InfraError> {
        let now = blueprint_db::now();
        let txn = self.db.begin().await.map_err(infra)?;
        let res = posts::Entity::update_many()
            .col_expr(posts::Column::DeletedAt, Expr::value(Some(now)))
            .col_expr(posts::Column::UpdatedAt, Expr::value(now))
            .filter(posts::Column::Id.eq(id))
            .filter(visible())
            .exec(&txn)
            .await
            .map_err(infra)?;
        commit_with_change(txn, res.rows_affected > 0, id, events).await
    }

    async fn insert_comment_with_event<F: BoardEventFactory>(
        &self,
        comment: NewComment,
        post_author_id: &str,
        events: &F,
    ) -> Result<Option<Comment>, InfraError> {
        let now = blueprint_db::now();
        let txn = self.db.begin().await.map_err(infra)?;
        let m = comments::ActiveModel {
            id: Set(uuid::Uuid::now_v7().to_string()),
            post_id: Set(comment.post_id),
            author_id: Set(comment.author_id),
            body: Set(comment.body.as_str().to_string()),
            created_at: Set(now),
            deleted_at: Set(None),
        }
        .insert(&txn)
        .await
        .map_err(infra)?;
        // After the insert, which SQLite needs first to wait for its turn.
        let post = visible_posts()
            .filter(posts::Column::Id.eq(&m.post_id))
            .lock_shared()
            .one(&txn)
            .await
            .map_err(infra)?;
        if post.is_none() {
            return Ok(None);
        }
        let comment = to_comment(m)?;
        append_event(&txn, events.comment_created(&comment, post_author_id)).await?;
        txn.commit().await.map_err(infra)?;
        Ok(Some(comment))
    }

    async fn load_comment(&self, id: &str) -> Result<Option<Comment>, InfraError> {
        active_comments()
            .filter(comments::Column::Id.eq(id))
            .one(&self.db)
            .await
            .map_err(infra)?
            .map(to_comment)
            .transpose()
    }

    async fn soft_delete_comment(&self, id: &str) -> Result<bool, InfraError> {
        delete_comment(&self.db, id).await
    }
}

/// False when there is no such comment left to delete.
pub(crate) async fn delete_comment<C: ConnectionTrait>(
    conn: &C,
    id: &str,
) -> Result<bool, InfraError> {
    let res = comments::Entity::update_many()
        .col_expr(
            comments::Column::DeletedAt,
            Expr::value(Some(blueprint_db::now())),
        )
        .filter(comments::Column::Id.eq(id))
        .filter(comments::Column::DeletedAt.is_null())
        .exec(conn)
        .await
        .map_err(infra)?;
    Ok(res.rows_affected > 0)
}

/// Records the post change when a row changed, then commits. Returns `changed`.
async fn commit_with_change<F: BoardEventFactory>(
    txn: sea_orm::DatabaseTransaction,
    changed: bool,
    id: &str,
    events: &F,
) -> Result<bool, InfraError> {
    if changed {
        append_event(&txn, events.post_changed(id)).await?;
    }
    txn.commit().await.map_err(infra)?;
    Ok(changed)
}

/// SQLite schema for the local fallback (`database.sqlite_fallback`).
/// Other databases are migrated by Flyway from the same folder tree.
pub const SQLITE_MIGRATIONS: &[blueprint_db::Migration] = &[
    blueprint_db::Migration {
        version: 1,
        sql: include_str!("../../../../migrations/board/sqlite/V1__init.sql"),
    },
    blueprint_db::Migration {
        version: 2,
        sql: include_str!("../../../../migrations/board/sqlite/V2__files.sql"),
    },
    blueprint_db::Migration {
        version: 3,
        sql: include_str!("../../../../migrations/board/sqlite/V3__member_profiles.sql"),
    },
    blueprint_db::Migration {
        version: 4,
        sql: include_str!("../../../../migrations/board/sqlite/V4__moderation.sql"),
    },
    blueprint_db::Migration {
        version: 5,
        sql: include_str!("../../../../migrations/board/sqlite/V5__comments_created_at_index.sql"),
    },
    blueprint_db::Migration {
        version: 6,
        sql: include_str!("../../../../migrations/board/sqlite/V6__files_created_at_index.sql"),
    },
    blueprint_db::Migration {
        version: 7,
        sql: include_str!("../../../../migrations/board/sqlite/V7__post_likes.sql"),
    },
    blueprint_db::Migration {
        version: 8,
        sql: include_str!("../../../../migrations/board/sqlite/V8__post_reports.sql"),
    },
    blueprint_db::Migration {
        version: 9,
        sql: include_str!("../../../../migrations/board/sqlite/V9__member_avatar.sql"),
    },
];

#[cfg(test)]
pub(crate) mod testing {
    use blueprint_db::Migration;
    use blueprint_db::testing::{Migrations, TestDb};
    use sea_orm::{
        ConnectOptions, Database, DatabaseConnection, DbBackend, FromQueryResult, Statement,
    };

    pub const MIGRATIONS: Migrations = Migrations {
        sqlite: super::SQLITE_MIGRATIONS,
        postgresql: &[
            Migration {
                version: 1,
                sql: include_str!("../../../../migrations/board/postgresql/V1__init.sql"),
            },
            Migration {
                version: 2,
                sql: include_str!("../../../../migrations/board/postgresql/V2__files.sql"),
            },
            Migration {
                version: 3,
                sql: include_str!(
                    "../../../../migrations/board/postgresql/V3__member_profiles.sql"
                ),
            },
            Migration {
                version: 4,
                sql: include_str!("../../../../migrations/board/postgresql/V4__moderation.sql"),
            },
            Migration {
                version: 5,
                sql: include_str!(
                    "../../../../migrations/board/postgresql/V5__comments_created_at_index.sql"
                ),
            },
            Migration {
                version: 6,
                sql: include_str!(
                    "../../../../migrations/board/postgresql/V6__files_created_at_index.sql"
                ),
            },
            Migration {
                version: 7,
                sql: include_str!("../../../../migrations/board/postgresql/V7__post_likes.sql"),
            },
            Migration {
                version: 8,
                sql: include_str!("../../../../migrations/board/postgresql/V8__post_reports.sql"),
            },
            Migration {
                version: 9,
                sql: include_str!("../../../../migrations/board/postgresql/V9__member_avatar.sql"),
            },
        ],
        mysql: &[
            Migration {
                version: 1,
                sql: include_str!("../../../../migrations/board/mysql/V1__init.sql"),
            },
            Migration {
                version: 2,
                sql: include_str!("../../../../migrations/board/mysql/V2__files.sql"),
            },
            Migration {
                version: 3,
                sql: include_str!("../../../../migrations/board/mysql/V3__member_profiles.sql"),
            },
            Migration {
                version: 4,
                sql: include_str!("../../../../migrations/board/mysql/V4__moderation.sql"),
            },
            Migration {
                version: 5,
                sql: include_str!(
                    "../../../../migrations/board/mysql/V5__comments_created_at_index.sql"
                ),
            },
            Migration {
                version: 6,
                sql: include_str!(
                    "../../../../migrations/board/mysql/V6__files_created_at_index.sql"
                ),
            },
            Migration {
                version: 7,
                sql: include_str!("../../../../migrations/board/mysql/V7__post_likes.sql"),
            },
            Migration {
                version: 8,
                sql: include_str!("../../../../migrations/board/mysql/V8__post_reports.sql"),
            },
            Migration {
                version: 9,
                sql: include_str!("../../../../migrations/board/mysql/V9__member_avatar.sql"),
            },
        ],
    };

    /// In-memory SQLite with the real migration applied, so tests also
    /// check the migration file.
    pub async fn sqlite() -> DatabaseConnection {
        blueprint_db::testing::sqlite(MIGRATIONS.sqlite).await.db
    }

    /// SQLite plus PostgreSQL and MySQL when their test URLs are set.
    pub async fn databases() -> Vec<TestDb> {
        blueprint_db::testing::databases(&MIGRATIONS).await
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
    pub async fn pool(db: &DatabaseConnection, n: u32) -> DatabaseConnection {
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
}
