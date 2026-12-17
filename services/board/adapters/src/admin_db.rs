//! SeaORM implementation of the administrators' port. Unlike [`crate::db`]
//! and [`crate::read_db`], its queries see hidden and deleted rows too.

use blueprint_db::audit::{self, NewAuditEntry};
use blueprint_db::search::{contains, within};
use blueprint_query::audit::{AuditEntry, AuditFilter};
use blueprint_query::{Page, PageRequest, Sort};
use board_application::InfraError;
use board_application::commands::BoardEventFactory;
use board_application::moderation::{
    ModeratedPost, ModerationStore, PostChange, PostFilter, PostStatus,
};
use board_application::queries::PostSort;
use sea_orm::entity::prelude::*;
use sea_orm::{
    ActiveValue::Set, Condition, DatabaseConnection, FromQueryResult, PaginatorTrait, QueryOrder,
    QuerySelect, TransactionTrait,
};
use serde_json::json;

use crate::db::append_event;
use crate::read_db::active_nicknames;
use crate::tables::{infra, ms, posts, visible};

#[derive(Clone)]
pub struct SeaOrmModerationStore {
    db: DatabaseConnection,
}

impl SeaOrmModerationStore {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

/// A post without its content, which lists do not show.
#[derive(FromQueryResult)]
struct PostRow {
    id: String,
    author_id: String,
    title: String,
    created_at: TimeDateTimeWithTimeZone,
    hidden_at: Option<TimeDateTimeWithTimeZone>,
    deleted_at: Option<TimeDateTimeWithTimeZone>,
}

impl PostRow {
    fn named(self, author_nickname: Option<String>) -> ModeratedPost {
        ModeratedPost {
            id: self.id,
            author_id: self.author_id,
            author_nickname,
            title: self.title,
            created_at_ms: ms(self.created_at),
            hidden_at_ms: self.hidden_at.map(ms),
            deleted_at_ms: self.deleted_at.map(ms),
        }
    }
}

fn post_has_status(status: PostStatus) -> Condition {
    use posts::Column::{DeletedAt, HiddenAt};
    match status {
        PostStatus::Visible => visible(),
        PostStatus::Hidden => Condition::all()
            .add(DeletedAt.is_null())
            .add(HiddenAt.is_not_null()),
        PostStatus::Deleted => Condition::all().add(DeletedAt.is_not_null()),
    }
}

impl ModerationStore for SeaOrmModerationStore {
    async fn post(&self, id: &str) -> Result<Option<(ModeratedPost, String)>, InfraError> {
        let found = posts::Entity::find_by_id(id)
            .one(&self.db)
            .await
            .map_err(infra)?;
        let Some(p) = found else {
            return Ok(None);
        };
        let mut names = active_nicknames(&self.db, [p.author_id.as_str()]).await?;
        let row = PostRow {
            id: p.id,
            author_id: p.author_id,
            title: p.title,
            created_at: p.created_at,
            hidden_at: p.hidden_at,
            deleted_at: p.deleted_at,
        };
        let name = names.remove(&row.author_id);
        Ok(Some((row.named(name), p.content)))
    }

    async fn posts(
        &self,
        filter: &PostFilter,
        page: &PageRequest,
        sort: Sort<PostSort>,
    ) -> Result<Page<ModeratedPost>, InfraError> {
        use posts::Column;
        let mut select =
            posts::Entity::find().filter(within(Column::CreatedAt, &filter.period).map_err(infra)?);
        if let Some(status) = filter.status {
            select = select.filter(post_has_status(status));
        }
        if let Some(author_id) = &filter.author_id {
            select = select.filter(Column::AuthorId.eq(author_id.as_str()));
        }
        if let Some(text) = &filter.title {
            select = select.filter(contains(Column::Title, text));
        }
        let total = select.clone().count(&self.db).await.map_err(infra)?;
        let column = match sort.field {
            PostSort::CreatedAt => Column::CreatedAt,
        };
        let order = blueprint_db::order(sort.direction);
        let rows = select
            .select_only()
            .columns([
                Column::Id,
                Column::AuthorId,
                Column::Title,
                Column::CreatedAt,
                Column::HiddenAt,
                Column::DeletedAt,
            ])
            .order_by(column, order.clone())
            .order_by(Column::Id, order)
            .offset(page.offset())
            .limit(page.limit())
            .into_model::<PostRow>()
            .all(&self.db)
            .await
            .map_err(infra)?;
        let names = active_nicknames(&self.db, rows.iter().map(|p| p.author_id.as_str())).await?;
        let items = rows
            .into_iter()
            .map(|p| {
                let name = names.get(&p.author_id).cloned();
                p.named(name)
            })
            .collect();
        Ok(Page::new(items, page, total))
    }

    async fn change_post<F: BoardEventFactory>(
        &self,
        actor_id: &str,
        id: &str,
        change: &PostChange,
        events: &F,
    ) -> Result<bool, InfraError> {
        let txn = self.db.begin().await.map_err(infra)?;
        let locked = posts::Entity::find_by_id(id)
            .filter(posts::Column::DeletedAt.is_null())
            .lock_exclusive()
            .one(&txn)
            .await
            .map_err(infra)?;
        let Some(post) = locked else {
            return Ok(false);
        };
        let now = blueprint_db::now();
        let mut row = posts::ActiveModel {
            id: Set(post.id),
            updated_at: Set(now),
            ..Default::default()
        };
        let detail = match change {
            PostChange::Hide(_) if post.hidden_at.is_some() => return Ok(true),
            PostChange::Unhide(_) if post.hidden_at.is_none() => return Ok(true),
            PostChange::Hide(reason) => {
                row.hidden_at = Set(Some(now));
                json!({ "reason": reason.as_str() })
            }
            PostChange::Unhide(reason) => {
                row.hidden_at = Set(None);
                json!({ "reason": reason.as_str() })
            }
            PostChange::Delete => {
                row.deleted_at = Set(Some(now));
                json!({ "authorId": post.author_id })
            }
        };
        row.update(&txn).await.map_err(infra)?;
        append_event(&txn, events.post_changed(id)).await?;
        record(&txn, actor_id, change.action(), id, detail).await?;
        txn.commit().await.map_err(infra)?;
        Ok(true)
    }

    async fn audit(
        &self,
        filter: &AuditFilter,
        page: &PageRequest,
    ) -> Result<Page<AuditEntry>, InfraError> {
        audit::page(&self.db, filter, page).await.map_err(infra)
    }
}

/// Writes the audit entry of a change in the caller's transaction.
async fn record<C: ConnectionTrait>(
    conn: &C,
    actor_id: &str,
    action: &str,
    target_id: &str,
    detail: serde_json::Value,
) -> Result<(), InfraError> {
    let entry = NewAuditEntry {
        id: uuid::Uuid::now_v7().to_string(),
        actor_id,
        action,
        target_id,
        detail: detail.to_string(),
    };
    audit::append(conn, entry).await.map_err(infra)
}

#[cfg(test)]
mod tests {
    use blueprint_db::outbox::SeaOrmOutbox;
    use blueprint_db::testing::{Migrations, databases};
    use blueprint_messaging::outbox::OutboxStore;
    use blueprint_query::SearchText;
    use blueprint_query::audit::Reason;
    use board_application::commands::BoardCommands;
    use board_application::search::PostSource;

    use super::*;
    use crate::db::{SeaOrmPostStore, testing};
    use crate::events::EnvelopeFactory;
    use crate::members::testing::Members;
    use crate::search_db::SeaOrmPostSource;
    use crate::tables::comments;

    type Commands = BoardCommands<SeaOrmPostStore, EnvelopeFactory, Members>;

    fn board(db: &DatabaseConnection) -> (Commands, SeaOrmModerationStore) {
        (
            BoardCommands::new(SeaOrmPostStore::new(db.clone()), EnvelopeFactory, Members),
            SeaOrmModerationStore::new(db.clone()),
        )
    }

    fn hide() -> PostChange {
        PostChange::Hide(Reason::parse("spam").unwrap())
    }

    async fn change(store: &SeaOrmModerationStore, id: &str, change: &PostChange) -> bool {
        let done = store
            .change_post("admin", id, change, &EnvelopeFactory)
            .await;
        done.unwrap()
    }

    #[tokio::test]
    async fn posts_are_found_by_status_author_and_title() {
        for t in testing::databases().await {
            let (cmd, store) = board(&t.db);
            let mut ids = Vec::new();
            for (author, title) in [
                ("a", "50%! Off"),
                ("a", "50 off"),
                ("b", "Plain_1"),
                ("b", "x"),
            ] {
                ids.push(cmd.create_post(author, title, "c").await.unwrap());
            }
            change(&store, &ids[1], &hide()).await;
            change(&store, &ids[2], &hide()).await;
            change(&store, &ids[2], &PostChange::Delete).await;

            let find = async |filter: PostFilter| {
                let page = PageRequest::default();
                let sort = Sort::asc(PostSort::CreatedAt);
                let found = store.posts(&filter, &page, sort).await.unwrap();
                assert_eq!(found.items.len() as u64, found.total_elements);
                let found: Vec<String> = found.items.into_iter().map(|p| p.id).collect();
                ids.iter().map(|id| found.contains(id)).collect::<Vec<_>>()
            };
            let status = |s| PostFilter {
                status: Some(s),
                ..PostFilter::default()
            };
            let title = |q| PostFilter {
                title: Some(SearchText::parse(q).unwrap()),
                ..PostFilter::default()
            };
            for (filter, want) in [
                (PostFilter::default(), [true; 4]),
                (status(PostStatus::Visible), [true, false, false, true]),
                (status(PostStatus::Hidden), [false, true, false, false]),
                (status(PostStatus::Deleted), [false, false, true, false]),
                (title("%! OFF"), [true, false, false, false]),
                (title("n_1"), [false, false, true, false]),
                (
                    PostFilter {
                        author_id: Some("b".into()),
                        ..PostFilter::default()
                    },
                    [false, false, true, true],
                ),
            ] {
                let text = format!("{}: {filter:?}", t.backend);
                assert_eq!(find(filter).await, want, "{text}");
            }
            t.cleanup().await;
        }
    }

    #[tokio::test]
    async fn a_change_is_recorded_once_and_not_made_without_its_record() {
        for t in testing::databases().await {
            let (cmd, store) = board(&t.db);
            let source = SeaOrmPostSource::new(t.db.clone());
            let outbox = SeaOrmOutbox::new(t.db.clone());
            let id = cmd.create_post("author", "t", "c").await.unwrap();
            for _ in 0..2 {
                assert!(change(&store, &id, &hide()).await);
            }
            let events = outbox.pending(10).await.unwrap().len();
            assert_eq!(events, 2, "one for the new post, one for hiding it");
            assert!(source.post(&id).await.unwrap().is_none(), "{}", t.backend);
            assert!(source.posts_after(None, 10).await.unwrap().is_empty());
            assert!(
                source
                    .posts(std::slice::from_ref(&id))
                    .await
                    .unwrap()
                    .is_empty()
            );
            let all = PageRequest::default();
            let log = store.audit(&AuditFilter::default(), &all).await.unwrap();
            assert_eq!(log.total_elements, 1, "{}", t.backend);
            assert_eq!(
                (log.items[0].action.as_str(), log.items[0].detail.as_str()),
                ("post.hide", r#"{"reason":"spam"}"#)
            );

            t.db.execute_unprepared("ALTER TABLE admin_audit_log RENAME TO audit_gone")
                .await
                .unwrap();
            let unhide = PostChange::Unhide(Reason::parse("ok").unwrap());
            for c in [&unhide, &PostChange::Delete] {
                let failed = store.change_post("admin", &id, c, &EnvelopeFactory).await;
                assert!(failed.is_err(), "{}", t.backend);
            }
            let (post, _) = store.post(&id).await.unwrap().unwrap();
            assert!(post.hidden_at_ms.is_some() && post.deleted_at_ms.is_none());
            assert_eq!(outbox.pending(10).await.unwrap().len(), events);
            t.cleanup().await;
        }
    }

    #[tokio::test]
    async fn a_comment_waits_for_an_administrators_change() {
        for t in testing::databases().await {
            if t.backend == "sqlite" {
                continue; // One writer at a time, so nothing runs in between.
            }
            let (cmd, _) = board(&t.db);
            for c in [hide(), PostChange::Delete] {
                let id = cmd.create_post("author", "t", "c").await.unwrap();
                let held = t.db.begin().await.unwrap();
                let lock = posts::Entity::find_by_id(&id).lock_exclusive();
                lock.one(&held).await.unwrap();
                let set = match c {
                    PostChange::Delete => "deleted_at",
                    _ => "hidden_at",
                };
                let sql = format!("UPDATE posts SET {set} = CURRENT_TIMESTAMP WHERE id = '{id}'");
                held.execute_unprepared(&sql).await.unwrap();
                let release = async {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    held.commit().await.unwrap();
                };
                let (late, ()) = tokio::join!(cmd.add_comment(&id, "reader", "late"), release);
                assert!(
                    matches!(late, Err(board_application::AppError::NotFound)),
                    "{} {set}: {late:?}",
                    t.backend
                );
            }
            let left = comments::Entity::find().count(&t.db).await.unwrap();
            assert_eq!(left, 0, "{}", t.backend);
            t.cleanup().await;
        }
    }

    #[tokio::test]
    async fn posts_from_before_moderation_stay_visible() {
        let all = testing::MIGRATIONS;
        let older = Migrations {
            sqlite: &all.sqlite[..3],
            postgresql: &all.postgresql[..3],
            mysql: &all.mysql[..3],
        };
        for t in databases(&older).await {
            let sql = "INSERT INTO posts (id, author_id, title, content, created_at, updated_at) VALUES \
                 ('old', 'a', 't', 'c', '2026-01-01 00:00:00+00:00', '2026-01-01 00:00:00+00:00')";
            t.db.execute_unprepared(sql).await.unwrap();
            let newer = match t.backend {
                "sqlite" => all.sqlite,
                "mysql" => all.mysql,
                _ => all.postgresql,
            };
            blueprint_db::apply_migrations(&t.db, newer).await.unwrap();
            let kept = SeaOrmPostSource::new(t.db.clone()).post("old").await;
            assert!(kept.unwrap().is_some(), "{}", t.backend);
            t.cleanup().await;
        }
    }
}
