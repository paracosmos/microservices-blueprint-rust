//! SeaORM implementation of the query-side port: post and comment views
//! read from board's tables, each named after its author from the author
//! copy (`member_profiles`).

use std::collections::HashMap;

use blueprint_query::{Page, PageRequest, Period, Sort};
use board_application::InfraError;
use board_application::queries::{BoardReadModel, CommentSort, CommentView, PostSort, PostView};
use sea_orm::entity::prelude::*;
use sea_orm::{DatabaseConnection, PaginatorTrait, QueryOrder, QuerySelect};

use crate::authors_db::{ACTIVE, member_profiles};
use crate::tables::{active_comments, comments, infra, ms, post_likes, posts, visible_posts};

/// What readers see of an active author.
#[derive(Debug, Clone)]
pub(crate) struct Author {
    pub nickname: String,
    pub avatar_url: Option<String>,
}

/// The active members among `user_ids`. Withdrawn, deleted
/// and not yet known members are left out.
pub(crate) async fn active_authors<C: ConnectionTrait>(
    db: &C,
    user_ids: impl IntoIterator<Item = &str>,
) -> Result<HashMap<String, Author>, InfraError> {
    let mut ids: Vec<String> = user_ids.into_iter().map(str::to_string).collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, Option<String>, Option<String>)> = member_profiles::Entity::find()
        .select_only()
        .column(member_profiles::Column::UserId)
        .column(member_profiles::Column::Nickname)
        .column(member_profiles::Column::AvatarUrl)
        .filter(member_profiles::Column::UserId.is_in(ids))
        .filter(member_profiles::Column::Status.eq(ACTIVE))
        .into_tuple()
        .all(db)
        .await
        .map_err(infra)?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, nickname, avatar_url)| {
            let nickname = nickname?;
            let author = Author {
                nickname,
                avatar_url,
            };
            Some((id, author))
        })
        .collect())
}

/// Nickname and photo of the author with `id`, if active.
pub(crate) fn shown(
    authors: &HashMap<String, Author>,
    id: &str,
) -> (Option<String>, Option<String>) {
    match authors.get(id).cloned() {
        Some(a) => (Some(a.nickname), a.avatar_url),
        None => (None, None),
    }
}

fn post_view(p: posts::Model, authors: &HashMap<String, Author>) -> PostView {
    let (author_nickname, author_avatar_url) = shown(authors, &p.author_id);
    PostView {
        author_nickname,
        author_avatar_url,
        created_at_ms: ms(p.created_at),
        id: p.id,
        author_id: p.author_id,
        title: p.title,
        content: p.content,
        like_count: p.like_count,
    }
}

fn comment_view(c: comments::Model, authors: &HashMap<String, Author>) -> CommentView {
    let (author_nickname, author_avatar_url) = shown(authors, &c.author_id);
    CommentView {
        author_nickname,
        author_avatar_url,
        created_at_ms: ms(c.created_at),
        id: c.id,
        post_id: c.post_id,
        author_id: c.author_id,
        body: c.body,
    }
}

#[derive(Clone)]
pub struct SeaOrmBoardReadModel {
    db: DatabaseConnection,
}

impl SeaOrmBoardReadModel {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    async fn post_row(&self, id: &str) -> Result<Option<posts::Model>, InfraError> {
        visible_posts()
            .filter(posts::Column::Id.eq(id))
            .one(&self.db)
            .await
            .map_err(infra)
    }
}

/// Whether everyone sees the post, reading its id only.
async fn visible<C: ConnectionTrait>(db: &C, id: &str) -> Result<bool, InfraError> {
    let found: Option<String> = visible_posts()
        .select_only()
        .column(posts::Column::Id)
        .filter(posts::Column::Id.eq(id))
        .into_tuple()
        .one(db)
        .await
        .map_err(infra)?;
    Ok(found.is_some())
}

impl BoardReadModel for SeaOrmBoardReadModel {
    async fn post(&self, id: &str) -> Result<Option<PostView>, InfraError> {
        let Some(row) = self.post_row(id).await? else {
            return Ok(None);
        };
        let authors = active_authors(&self.db, [row.author_id.as_str()]).await?;
        Ok(Some(post_view(row, &authors)))
    }

    async fn post_visible(&self, id: &str) -> Result<bool, InfraError> {
        visible(&self.db, id).await
    }

    async fn posts(
        &self,
        page: &PageRequest,
        period: &Period,
        sort: Sort<PostSort>,
    ) -> Result<Page<PostView>, InfraError> {
        let select = visible_posts()
            .filter(blueprint_db::search::within(posts::Column::CreatedAt, period).map_err(infra)?);
        let total = select.clone().count(&self.db).await.map_err(infra)?;
        let column = match sort.field {
            PostSort::CreatedAt => posts::Column::CreatedAt,
        };
        let order = blueprint_db::order(sort.direction);
        let rows = select
            .order_by(column, order.clone())
            .order_by(posts::Column::Id, order)
            .offset(page.offset())
            .limit(page.limit())
            .all(&self.db)
            .await
            .map_err(infra)?;
        let authors = active_authors(&self.db, rows.iter().map(|p| p.author_id.as_str())).await?;
        let items = rows.into_iter().map(|p| post_view(p, &authors)).collect();
        Ok(Page::new(items, page, total))
    }

    async fn comment(&self, id: &str) -> Result<Option<CommentView>, InfraError> {
        let Some(row) = active_comments()
            .filter(comments::Column::Id.eq(id))
            .one(&self.db)
            .await
            .map_err(infra)?
        else {
            return Ok(None);
        };
        if !visible(&self.db, &row.post_id).await? {
            return Ok(None);
        }
        let authors = active_authors(&self.db, [row.author_id.as_str()]).await?;
        Ok(Some(comment_view(row, &authors)))
    }

    async fn liked_post_ids(
        &self,
        user_id: &str,
        post_ids: &[String],
    ) -> Result<Vec<String>, InfraError> {
        let liked: Vec<String> = post_likes::Entity::find()
            .select_only()
            .column(post_likes::Column::PostId)
            .filter(post_likes::Column::UserId.eq(user_id))
            .filter(post_likes::Column::PostId.is_in(post_ids.iter().cloned()))
            .into_tuple()
            .all(&self.db)
            .await
            .map_err(infra)?;
        if liked.is_empty() {
            return Ok(liked);
        }
        visible_posts()
            .select_only()
            .column(posts::Column::Id)
            .filter(posts::Column::Id.is_in(liked))
            .into_tuple()
            .all(&self.db)
            .await
            .map_err(infra)
    }

    async fn comments(
        &self,
        post_id: &str,
        page: &PageRequest,
        sort: Sort<CommentSort>,
    ) -> Result<Page<CommentView>, InfraError> {
        let select = active_comments().filter(comments::Column::PostId.eq(post_id));
        let total = select.clone().count(&self.db).await.map_err(infra)?;
        let column = match sort.field {
            CommentSort::CreatedAt => comments::Column::CreatedAt,
        };
        let order = blueprint_db::order(sort.direction);
        let rows = select
            .order_by(column, order.clone())
            .order_by(comments::Column::Id, order)
            .offset(page.offset())
            .limit(page.limit())
            .all(&self.db)
            .await
            .map_err(infra)?;
        let authors = active_authors(&self.db, rows.iter().map(|c| c.author_id.as_str())).await?;
        let items = rows
            .into_iter()
            .map(|c| comment_view(c, &authors))
            .collect();
        Ok(Page::new(items, page, total))
    }
}

#[cfg(test)]
mod tests {
    use blueprint_db::outbox::SeaOrmOutbox;
    use blueprint_messaging::outbox::OutboxStore;
    use blueprint_query::Direction;
    use board_application::AppError;
    use board_application::authors::{AuthorService, AuthorSnapshot, AuthorStatus};
    use board_application::commands::BoardCommands;
    use board_application::queries::BoardQueries;
    use sea_orm::sea_query::Expr;
    use time::OffsetDateTime;

    use super::*;
    use crate::authors_db::SeaOrmAuthorProfiles;
    use crate::db::{SeaOrmPostStore, testing};
    use crate::events::EnvelopeFactory;
    use crate::likes_db::SeaOrmLikeStore;
    use crate::members::testing::Members;

    const NEWEST: Sort<PostSort> = Sort {
        field: PostSort::CreatedAt,
        direction: Direction::Desc,
    };
    const OLDEST: Sort<CommentSort> = Sort {
        field: CommentSort::CreatedAt,
        direction: Direction::Asc,
    };

    type Commands = BoardCommands<SeaOrmPostStore, EnvelopeFactory, Members, SeaOrmLikeStore>;

    fn sides(db: &DatabaseConnection) -> (Commands, BoardQueries<SeaOrmBoardReadModel>) {
        (
            BoardCommands::new(
                SeaOrmPostStore::new(db.clone()),
                EnvelopeFactory,
                Members,
                SeaOrmLikeStore::new(db.clone()),
            ),
            BoardQueries::new(SeaOrmBoardReadModel::new(db.clone())),
        )
    }

    #[tokio::test]
    async fn posts_comments_outbox_and_soft_delete() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            posts_comments_outbox_and_soft_delete_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn posts_comments_outbox_and_soft_delete_on(db: DatabaseConnection) {
        let (cmd, q) = sides(&db);
        let outbox = SeaOrmOutbox::new(db.clone());

        let p1 = cmd.create_post("author", "first", "body").await.unwrap();
        let p2 = cmd.create_post("author", "second", "body").await.unwrap();
        let page = q
            .posts(&PageRequest::new(0, 1).unwrap(), &Period::default(), NEWEST)
            .await
            .unwrap();
        assert_eq!(page.total_elements, 2);
        assert_eq!(page.items[0].id, p2, "newest first");
        let created = outbox.pending(10).await.unwrap();
        assert_eq!(created.len(), 2, "one post change per new post");
        assert!(created[0].body.contains(&format!(r#""postId":"{p1}""#)));
        let ids: Vec<String> = created.iter().map(|e| e.id.clone()).collect();
        outbox.mark_published(&ids).await.unwrap();

        cmd.add_comment(&p1, "reader", "nice").await.unwrap();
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

        let second = cmd.add_comment(&p1, "reader", "second").await.unwrap();
        AuthorService::new(
            SeaOrmAuthorProfiles::new(db.clone()),
            SeaOrmLikeStore::new(db.clone()),
            crate::reports_db::SeaOrmReportStore::new(db.clone()),
        )
        .apply(AuthorSnapshot {
            user_id: "reader".into(),
            nickname: Some("kim".into()),
            avatar_url: None,
            status: AuthorStatus::Active,
            version: 1,
        })
        .await
        .unwrap();
        let view = q.comment(&second).await.unwrap();
        assert_eq!(
            (view.body.as_str(), view.author_nickname.as_deref()),
            ("second", Some("kim"))
        );
        let page = q
            .comments(&p1, &PageRequest::new(1, 1).unwrap(), OLDEST)
            .await
            .unwrap();
        assert_eq!(page.total_elements, 2);
        assert_eq!(page.items[0].body, "second", "oldest first");

        assert!(matches!(
            cmd.delete_post(&p1, "reader").await,
            Err(AppError::Forbidden)
        ));
        cmd.delete_post(&p1, "author").await.unwrap();
        assert!(
            matches!(q.comment(&second).await, Err(AppError::NotFound)),
            "a deleted post hides its comments"
        );
        assert!(matches!(q.post(&p1).await, Err(AppError::NotFound)));
        assert!(matches!(
            q.comments(&p1, &PageRequest::default(), OLDEST).await,
            Err(AppError::NotFound)
        ));
        assert_eq!(
            q.posts(&PageRequest::default(), &Period::default(), NEWEST)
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
        let (cmd, q) = sides(&db);
        let post = cmd.create_post("author", "first", "body").await.unwrap();
        let created_at_ms = q.post(&post).await.unwrap().created_at_ms;
        cmd.update_post(&post, "author", "second", "edited")
            .await
            .unwrap();
        let stored = q.post(&post).await.unwrap();
        assert_eq!(stored.title, "second");
        assert_eq!(stored.content, "edited");
        assert_eq!(stored.created_at_ms, created_at_ms);

        cmd.delete_post(&post, "author").await.unwrap();
        assert!(matches!(
            cmd.update_post(&post, "author", "x", "y").await,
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
        let (cmd, q) = sides(&db);
        let id = cmd.create_post("a", "t", "c").await.unwrap();
        let day_start = 1_767_225_600; // 2026-01-01T00:00:00Z
        let day = Period::parse(Some("2026-01-01"), Some("2026-01-01")).unwrap();
        for (at, found) in [
            (day_start - 1, 0),
            (day_start, 1),
            (day_start + 86_399, 1),
            (day_start + 86_400, 0),
        ] {
            created_at(&db, &id, at).await;
            let page = q.posts(&PageRequest::default(), &day, NEWEST).await;
            assert_eq!(page.unwrap().total_elements, found, "{at}");
        }
    }

    /// Moves a post or a comment to a time, in Unix seconds.
    async fn created_at(db: &DatabaseConnection, id: &str, at: i64) {
        let at = OffsetDateTime::from_unix_timestamp(at).unwrap();
        posts::Entity::update_many()
            .col_expr(posts::Column::CreatedAt, Expr::value(at))
            .filter(posts::Column::Id.eq(id))
            .exec(db)
            .await
            .unwrap();
        comments::Entity::update_many()
            .col_expr(comments::Column::CreatedAt, Expr::value(at))
            .filter(comments::Column::Id.eq(id))
            .exec(db)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn lists_follow_the_creation_time_not_the_id() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            lists_follow_the_creation_time_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn lists_follow_the_creation_time_on(db: DatabaseConnection) {
        let (cmd, q) = sides(&db);
        // given: the row with the greater id is the older one
        let mut posts = Vec::new();
        for title in ["a", "b"] {
            posts.push(cmd.create_post("u", title, "c").await.unwrap());
        }
        let mut comments = Vec::new();
        for body in ["a", "b"] {
            comments.push(cmd.add_comment(&posts[0], "u", body).await.unwrap());
        }
        let parent = posts[0].clone();
        for ids in [&mut posts, &mut comments] {
            ids.sort();
            created_at(&db, &ids[1], 1_700_000_000).await;
            created_at(&db, &ids[0], 1_700_000_001).await;
        }
        let all = PageRequest::default();
        // then
        for (direction, first) in [(Direction::Asc, 1), (Direction::Desc, 0)] {
            let sort = Sort {
                field: PostSort::CreatedAt,
                direction,
            };
            let found = q.posts(&all, &Period::default(), sort).await.unwrap();
            assert_eq!(found.items[0].id, posts[first], "{direction:?}");
            let sort = Sort {
                field: CommentSort::CreatedAt,
                direction,
            };
            let found = q.comments(&parent, &all, sort).await.unwrap();
            assert_eq!(found.items[0].id, comments[first], "{direction:?}");
        }
    }

    #[tokio::test]
    async fn rows_of_the_same_instant_page_without_repeats_in_both_directions() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            rows_of_the_same_instant_page_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn rows_of_the_same_instant_page_on(db: DatabaseConnection) {
        let (cmd, q) = sides(&db);
        let mut post_ids = Vec::new();
        for title in ["a", "b", "c"] {
            post_ids.push(cmd.create_post("u", title, "c").await.unwrap());
        }
        let mut comment_ids = Vec::new();
        for body in ["a", "b", "c"] {
            comment_ids.push(cmd.add_comment(&post_ids[0], "u", body).await.unwrap());
        }
        let at = OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
        posts::Entity::update_many()
            .col_expr(posts::Column::CreatedAt, Expr::value(at))
            .exec(&db)
            .await
            .unwrap();
        comments::Entity::update_many()
            .col_expr(comments::Column::CreatedAt, Expr::value(at))
            .exec(&db)
            .await
            .unwrap();

        for direction in [Direction::Asc, Direction::Desc] {
            let (mut seen_posts, mut seen_comments) = (Vec::new(), Vec::new());
            for n in 0..3 {
                let page = PageRequest::new(n, 1).unwrap();
                let sort = Sort {
                    field: PostSort::CreatedAt,
                    direction,
                };
                let found = q.posts(&page, &Period::default(), sort).await.unwrap();
                seen_posts.extend(found.items.into_iter().map(|p| p.id));
                let sort = Sort {
                    field: CommentSort::CreatedAt,
                    direction,
                };
                let found = q.comments(&post_ids[0], &page, sort).await.unwrap();
                seen_comments.extend(found.items.into_iter().map(|c| c.id));
            }
            for (seen, ids) in [(seen_posts, &post_ids), (seen_comments, &comment_ids)] {
                let mut want = ids.clone();
                want.sort();
                if direction == Direction::Desc {
                    want.reverse();
                }
                assert_eq!(seen, want, "{direction:?}");
            }
        }
    }
}
