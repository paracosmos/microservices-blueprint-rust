//! SeaORM implementation of the board ports.
//!
//! Soft-delete rule: reads go through [`active_posts`] / [`active_comments`].

use blueprint_db::outbox::{self, NewOutboxEvent};
use board_application::{
    BoardEventFactory, BoardRepository, InfraError, NewComment, OutboxEvent, Page, PostQuery,
};
use board_domain::{Comment, CommentBody, Content, Post, Title};
use sea_orm::entity::prelude::*;
use sea_orm::{
    ActiveValue::Set, ConnectionTrait, DatabaseConnection, PaginatorTrait, QueryOrder, QuerySelect,
    TransactionTrait,
};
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

fn infra(e: DbErr) -> InfraError {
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

fn active_posts() -> Select<posts::Entity> {
    posts::Entity::find().filter(posts::Column::DeletedAt.is_null())
}

fn active_comments() -> Select<comments::Entity> {
    comments::Entity::find().filter(comments::Column::DeletedAt.is_null())
}

fn ms(t: OffsetDateTime) -> i64 {
    (t.unix_timestamp_nanos() / 1_000_000) as i64
}

/// Range bound in whole seconds (see `blueprint_db::now`): `from` rounds
/// down, `to` (exclusive) rounds up.
fn bound(v: i64, round_up: bool) -> Result<OffsetDateTime, InfraError> {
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
pub struct SeaOrmBoardRepository {
    db: DatabaseConnection,
}

impl SeaOrmBoardRepository {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

impl BoardRepository for SeaOrmBoardRepository {
    async fn insert_post<F: BoardEventFactory>(
        &self,
        author_id: &str,
        title: Title,
        content: Content,
        events: &F,
    ) -> Result<Post, InfraError> {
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
        to_post(m)
    }

    async fn find_active_post(&self, id: &str) -> Result<Option<Post>, InfraError> {
        active_posts()
            .filter(posts::Column::Id.eq(id))
            .one(&self.db)
            .await
            .map_err(infra)?
            .map(to_post)
            .transpose()
    }

    async fn list_active_posts(&self, q: &PostQuery) -> Result<Page<Post>, InfraError> {
        let mut select = active_posts();
        if let Some(from) = q.from_ms {
            select = select.filter(posts::Column::CreatedAt.gte(bound(from, false)?));
        }
        if let Some(to) = q.to_ms {
            select = select.filter(posts::Column::CreatedAt.lt(bound(to, true)?));
        }
        let total = select.clone().count(&self.db).await.map_err(infra)?;
        let rows = select
            .order_by_desc(posts::Column::CreatedAt)
            .order_by_desc(posts::Column::Id)
            .offset(q.page * q.size)
            .limit(q.size)
            .all(&self.db)
            .await
            .map_err(infra)?;
        Ok(Page {
            items: rows.into_iter().map(to_post).collect::<Result<_, _>>()?,
            page: q.page,
            size: q.size,
            total_elements: total,
        })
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

    async fn list_comments(
        &self,
        post_id: &str,
        page: u64,
        size: u64,
    ) -> Result<Page<Comment>, InfraError> {
        let select = active_comments().filter(comments::Column::PostId.eq(post_id));
        let total = select.clone().count(&self.db).await.map_err(infra)?;
        let rows = select
            .order_by_asc(comments::Column::CreatedAt)
            .order_by_asc(comments::Column::Id)
            .offset(page * size)
            .limit(size)
            .all(&self.db)
            .await
            .map_err(infra)?;
        Ok(Page {
            items: rows.into_iter().map(to_comment).collect::<Result<_, _>>()?,
            page,
            size,
            total_elements: total,
        })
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

#[cfg(test)]
mod tests {
    use board_application::{AppError, BoardService};

    use super::*;
    use blueprint_db::outbox::SeaOrmOutbox;
    use blueprint_messaging::outbox::OutboxStore;

    use crate::events::EnvelopeFactory;
    use crate::members::testing::Members;

    #[tokio::test]
    async fn posts_comments_outbox_and_soft_delete() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            posts_comments_outbox_and_soft_delete_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn posts_comments_outbox_and_soft_delete_on(db: DatabaseConnection) {
        let repo = SeaOrmBoardRepository::new(db.clone());
        let outbox = SeaOrmOutbox::new(db);
        let svc = BoardService::new(repo.clone(), EnvelopeFactory, Members);

        let p1 = svc.create_post("author", "first", "body").await.unwrap();
        let p2 = svc.create_post("author", "second", "body").await.unwrap();
        let page = svc
            .list_posts(PostQuery {
                page: 0,
                size: 1,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(page.total_elements, 2);
        assert_eq!(page.items[0].id, p2.id, "newest first");
        let created = outbox.pending(10).await.unwrap();
        assert_eq!(created.len(), 2, "one post change per new post");
        assert!(
            created[0]
                .body
                .contains(&format!(r#""postId":"{}""#, p1.id))
        );
        let ids: Vec<String> = created.iter().map(|e| e.id.clone()).collect();
        outbox.mark_published(&ids).await.unwrap();

        svc.add_comment(&p1.id, "reader", "nice").await.unwrap();
        let pending = outbox.pending(10).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].body.contains(r#""postAuthorId":"author""#));
        outbox
            .mark_published(&[pending[0].id.clone()])
            .await
            .unwrap();
        assert!(outbox.pending(10).await.unwrap().is_empty());
        assert_eq!(
            outbox
                .purge_published(std::time::Duration::from_secs(3600))
                .await
                .unwrap(),
            0,
            "recently published rows stay"
        );
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        assert_eq!(
            outbox
                .purge_published(std::time::Duration::ZERO)
                .await
                .unwrap(),
            3
        );

        svc.add_comment(&p1.id, "reader", "second").await.unwrap();
        let page = svc.comments(&p1.id, 1, 1).await.unwrap();
        assert_eq!(page.total_elements, 2);
        assert_eq!(page.items[0].body.as_str(), "second", "oldest first");

        assert!(matches!(
            svc.delete_post(&p1.id, "reader").await,
            Err(AppError::Forbidden)
        ));
        svc.delete_post(&p1.id, "author").await.unwrap();
        assert!(matches!(
            svc.get_post(&p1.id).await,
            Err(AppError::NotFound)
        ));
        assert!(matches!(
            svc.comments(&p1.id, 0, 0).await,
            Err(AppError::NotFound)
        ));
        assert_eq!(
            svc.list_posts(PostQuery::default())
                .await
                .unwrap()
                .total_elements,
            1
        );
    }

    #[tokio::test]
    async fn edit_changes_only_an_active_post() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            edit_changes_only_an_active_post_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn edit_changes_only_an_active_post_on(db: DatabaseConnection) {
        let svc = BoardService::new(SeaOrmBoardRepository::new(db), EnvelopeFactory, Members);
        let post = svc.create_post("author", "first", "body").await.unwrap();
        svc.update_post(&post.id, "author", "second", "edited")
            .await
            .unwrap();
        let stored = svc.get_post(&post.id).await.unwrap();
        assert_eq!(stored.title.as_str(), "second");
        assert_eq!(stored.content.as_str(), "edited");
        assert_eq!(stored.created_at_ms, post.created_at_ms);

        svc.delete_post(&post.id, "author").await.unwrap();
        assert!(matches!(
            svc.update_post(&post.id, "author", "x", "y").await,
            Err(AppError::NotFound)
        ));
    }

    #[tokio::test]
    async fn date_range_filter() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            date_range_filter_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn date_range_filter_on(db: DatabaseConnection) {
        let svc = BoardService::new(SeaOrmBoardRepository::new(db), EnvelopeFactory, Members);
        let p = svc.create_post("a", "t", "c").await.unwrap();
        let hit = PostQuery {
            from_ms: Some(p.created_at_ms),
            to_ms: Some(p.created_at_ms + 1),
            ..Default::default()
        };
        assert_eq!(svc.list_posts(hit).await.unwrap().total_elements, 1);
        let miss = PostQuery {
            from_ms: Some(p.created_at_ms + 1_000),
            ..Default::default()
        };
        assert_eq!(svc.list_posts(miss).await.unwrap().total_elements, 0);
    }
}
