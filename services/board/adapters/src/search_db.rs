//! Reads posts from board's database (the source of truth) to build search
//! documents and to show search results, each named after its author from
//! the author copy (`member_profiles`).

use board_application::InfraError;
use board_application::search::{PostDocument, PostSource};
use sea_orm::entity::prelude::*;
use sea_orm::{DatabaseConnection, QueryOrder, QuerySelect};

use crate::read_db::{active_authors, shown};
use crate::tables::{infra, posts, visible, visible_posts};

#[derive(Clone)]
pub struct SeaOrmPostSource {
    db: DatabaseConnection,
}

impl SeaOrmPostSource {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// Documents for `rows`, named after their active authors.
    async fn documents(&self, rows: Vec<posts::Model>) -> Result<Vec<PostDocument>, InfraError> {
        let authors = active_authors(&self.db, rows.iter().map(|p| p.author_id.as_str())).await?;
        Ok(rows
            .into_iter()
            .map(|p| {
                let (author_nickname, author_avatar_url) = shown(&authors, &p.author_id);
                PostDocument {
                    author_nickname,
                    author_avatar_url,
                    created_at_ms: (p.created_at.unix_timestamp_nanos() / 1_000_000) as i64,
                    id: p.id,
                    author_id: p.author_id,
                    title: p.title,
                    content: p.content,
                    like_count: p.like_count,
                }
            })
            .collect())
    }
}

impl PostSource for SeaOrmPostSource {
    async fn post(&self, id: &str) -> Result<Option<PostDocument>, InfraError> {
        let row = posts::Entity::find_by_id(id)
            .filter(visible())
            .one(&self.db)
            .await
            .map_err(infra)?;
        Ok(self
            .documents(row.into_iter().collect())
            .await?
            .into_iter()
            .next())
    }

    async fn posts_after(
        &self,
        after: Option<&str>,
        limit: u64,
    ) -> Result<Vec<PostDocument>, InfraError> {
        let mut select = visible_posts();
        if let Some(after) = after {
            select = select.filter(posts::Column::Id.gt(after));
        }
        let rows = select
            .order_by_asc(posts::Column::Id)
            .limit(limit)
            .all(&self.db)
            .await
            .map_err(infra)?;
        self.documents(rows).await
    }

    async fn posts(&self, ids: &[String]) -> Result<Vec<PostDocument>, InfraError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = visible_posts()
            .filter(posts::Column::Id.is_in(ids.to_vec()))
            .all(&self.db)
            .await
            .map_err(infra)?;
        self.documents(rows).await
    }
}

#[cfg(test)]
mod tests {
    use board_application::authors::{AuthorService, AuthorSnapshot, AuthorStatus};
    use board_application::commands::BoardCommands;

    use super::*;
    use crate::authors_db::SeaOrmAuthorProfiles;
    use board_application::queries::BoardReadModel;

    use crate::db::{SeaOrmPostStore, testing};
    use crate::events::EnvelopeFactory;
    use crate::members::testing::Members;
    use crate::read_db::SeaOrmBoardReadModel;

    #[tokio::test]
    async fn documents_carry_the_active_authors_nickname_and_skip_deleted_posts() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            documents_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn documents_on(db: DatabaseConnection) {
        // given
        let board = BoardCommands::new(
            SeaOrmPostStore::new(db.clone()),
            EnvelopeFactory,
            Members,
            crate::likes_db::SeaOrmLikeStore::new(db.clone()),
        );
        let authors = AuthorService::new(
            SeaOrmAuthorProfiles::new(db.clone()),
            crate::likes_db::SeaOrmLikeStore::new(db.clone()),
            crate::reports_db::SeaOrmReportStore::new(db.clone()),
        );
        let snapshot = |user: &str, status, version| AuthorSnapshot {
            user_id: user.into(),
            nickname: Some(format!("{user}-name")),
            avatar_url: None,
            status,
            version,
        };
        authors
            .apply(snapshot("a", AuthorStatus::Active, 1))
            .await
            .unwrap();
        authors
            .apply(snapshot("b", AuthorStatus::Withdrawn, 1))
            .await
            .unwrap();
        let p1 = board.create_post("a", "first", "body").await.unwrap();
        let p2 = board.create_post("b", "second", "body").await.unwrap();
        let p3 = board.create_post("a", "third", "body").await.unwrap();
        board.delete_post(&p3, "a").await.unwrap();
        let source = SeaOrmPostSource::new(db.clone());
        // when
        let one = source.post(&p1).await.unwrap().unwrap();
        let all = source.posts_after(None, 10).await.unwrap();
        let after_p1 = source.posts_after(Some(&p1), 10).await.unwrap();
        let some = source
            .posts(&[p3.clone(), p2.clone(), "missing".into()])
            .await
            .unwrap();
        // then
        assert_eq!(one.author_nickname.as_deref(), Some("a-name"));
        let stored = SeaOrmBoardReadModel::new(db.clone())
            .post(&p1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(one.created_at_ms, stored.created_at_ms);
        assert_eq!(all.len(), 2, "the deleted post is left out");
        assert_eq!(all[1].author_nickname, None, "withdrawn author");
        assert_eq!(after_p1[0].id, p2);
        assert_eq!(some.len(), 1, "deleted and missing posts are left out");
        assert_eq!(some[0].id, p2);
        assert!(source.post(&p3).await.unwrap().is_none());
    }
}
