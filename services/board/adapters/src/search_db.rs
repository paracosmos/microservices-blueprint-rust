//! Reads posts from board's database for the search index, with each
//! author's nickname from the author copy (`member_profiles`).

use board_application::InfraError;
use board_application::search::{PostDocument, PostSource};
use sea_orm::entity::prelude::*;
use sea_orm::{DatabaseConnection, QueryOrder, QuerySelect};

use crate::authors_db::{ACTIVE, member_profiles};
use crate::db::posts;

fn infra(e: DbErr) -> InfraError {
    InfraError(e.to_string())
}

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
        let mut authors: Vec<String> = rows.iter().map(|p| p.author_id.clone()).collect();
        authors.sort_unstable();
        authors.dedup();
        let names: std::collections::HashMap<String, String> = if authors.is_empty() {
            Default::default()
        } else {
            member_profiles::Entity::find()
                .select_only()
                .column(member_profiles::Column::UserId)
                .column(member_profiles::Column::Nickname)
                .filter(member_profiles::Column::UserId.is_in(authors))
                .filter(member_profiles::Column::Status.eq(ACTIVE))
                .into_tuple::<(String, Option<String>)>()
                .all(&self.db)
                .await
                .map_err(infra)?
                .into_iter()
                .filter_map(|(id, name)| Some((id, name?)))
                .collect()
        };
        Ok(rows
            .into_iter()
            .map(|p| PostDocument {
                author_nickname: names.get(&p.author_id).cloned(),
                created_at_ms: (p.created_at.unix_timestamp_nanos() / 1_000_000) as i64,
                id: p.id,
                author_id: p.author_id,
                title: p.title,
                content: p.content,
            })
            .collect())
    }
}

impl PostSource for SeaOrmPostSource {
    async fn post(&self, id: &str) -> Result<Option<PostDocument>, InfraError> {
        let row = posts::Entity::find_by_id(id)
            .filter(posts::Column::DeletedAt.is_null())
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
        let mut select = posts::Entity::find().filter(posts::Column::DeletedAt.is_null());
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
        let rows = posts::Entity::find()
            .filter(posts::Column::Id.is_in(ids.to_vec()))
            .filter(posts::Column::DeletedAt.is_null())
            .all(&self.db)
            .await
            .map_err(infra)?;
        self.documents(rows).await
    }
}

#[cfg(test)]
mod tests {
    use board_application::BoardService;
    use board_application::authors::{AuthorService, AuthorSnapshot, AuthorStatus};

    use super::*;
    use crate::authors_db::SeaOrmAuthorProfiles;
    use crate::db::{SeaOrmBoardRepository, testing};
    use crate::events::EnvelopeFactory;
    use crate::members::testing::Members;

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
        let board = BoardService::new(
            SeaOrmBoardRepository::new(db.clone()),
            EnvelopeFactory,
            Members,
        );
        let authors = AuthorService::new(SeaOrmAuthorProfiles::new(db.clone()));
        let snapshot = |user: &str, status, version| AuthorSnapshot {
            user_id: user.into(),
            nickname: Some(format!("{user}-name")),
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
        board.delete_post(&p3.id, "a").await.unwrap();
        let source = SeaOrmPostSource::new(db);
        // when
        let one = source.post(&p1.id).await.unwrap().unwrap();
        let all = source.posts_after(None, 10).await.unwrap();
        let after_p1 = source.posts_after(Some(&p1.id), 10).await.unwrap();
        let some = source
            .posts(&[p3.id.clone(), p2.id.clone(), "missing".into()])
            .await
            .unwrap();
        // then
        assert_eq!(one.author_nickname.as_deref(), Some("a-name"));
        assert_eq!(one.created_at_ms, p1.created_at_ms);
        assert_eq!(all.len(), 2, "the deleted post is left out");
        assert_eq!(all[1].author_nickname, None, "withdrawn author");
        assert_eq!(after_p1[0].id, p2.id);
        assert_eq!(some.len(), 1, "deleted and missing posts are left out");
        assert_eq!(some[0].id, p2.id);
        assert!(source.post(&p3.id).await.unwrap().is_none());
    }
}
