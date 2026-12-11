//! SeaORM implementation of the command-side port: the board tables and
//! the write model. The query side reads the same tables in [`crate::read_db`].
//!
//! Soft-delete rule: reads go through [`active_posts`] / [`active_comments`].

use blueprint_db::outbox::{self, NewOutboxEvent};
use board_application::commands::{NewComment, PostStore};
use board_application::{BoardEventFactory, InfraError, OutboxEvent};
use board_domain::{Comment, CommentBody, Content, Post, Title};
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DatabaseConnection, TransactionTrait};
use time::OffsetDateTime;

pub mod posts {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "posts")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub author_id: String,
        pub title: String,
        pub content: String,
        pub created_at: TimeDateTimeWithTimeZone,
        pub updated_at: TimeDateTimeWithTimeZone,
        pub deleted_at: Option<TimeDateTimeWithTimeZone>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod comments {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "comments")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub post_id: String,
        pub author_id: String,
        pub body: String,
        pub created_at: TimeDateTimeWithTimeZone,
        pub deleted_at: Option<TimeDateTimeWithTimeZone>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub(crate) fn infra(e: DbErr) -> InfraError {
    InfraError(e.to_string())
}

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

pub(crate) fn active_posts() -> Select<posts::Entity> {
    posts::Entity::find().filter(posts::Column::DeletedAt.is_null())
}

pub(crate) fn active_comments() -> Select<comments::Entity> {
    comments::Entity::find().filter(comments::Column::DeletedAt.is_null())
}

pub(crate) fn ms(t: OffsetDateTime) -> i64 {
    (t.unix_timestamp_nanos() / 1_000_000) as i64
}

/// Range bound in whole seconds (see `blueprint_db::now`): `from` rounds
/// down, `to` (exclusive) rounds up.
pub(crate) fn bound(v: i64, round_up: bool) -> Result<OffsetDateTime, InfraError> {
    let secs = if round_up {
        v.div_euclid(1000) + i64::from(v.rem_euclid(1000) != 0)
    } else {
        v.div_euclid(1000)
    };
    OffsetDateTime::from_unix_timestamp(secs).map_err(|e| InfraError(e.to_string()))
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
        active_posts()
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
            deleted_at: Set(None),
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
            .filter(posts::Column::DeletedAt.is_null())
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
            .filter(posts::Column::DeletedAt.is_null())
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
    ) -> Result<Comment, InfraError> {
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
        let comment = to_comment(m)?;
        append_event(&txn, events.comment_created(&comment, post_author_id)).await?;
        txn.commit().await.map_err(infra)?;
        Ok(comment)
    }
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
];

#[cfg(test)]
pub(crate) mod testing {
    use blueprint_db::Migration;
    use blueprint_db::testing::{Migrations, TestDb};
    use sea_orm::DatabaseConnection;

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
}
