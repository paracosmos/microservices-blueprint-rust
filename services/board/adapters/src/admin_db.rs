//! SeaORM implementation of the administrators' port. Unlike [`crate::db`]
//! and [`crate::read_db`], its queries see hidden and deleted rows too.

use std::collections::HashMap;

use blueprint_db::audit::{self, NewAuditEntry};
use blueprint_db::search::{contains, within};
use blueprint_query::audit::{AuditEntry, AuditFilter};
use blueprint_query::{Page, PageRequest, Sort};
use board_application::InfraError;
use board_application::commands::BoardEventFactory;
use board_application::moderation::{
    CommentFilter, CommentStatus, ModeratedComment, ModeratedPost, ModeratedPostDetail,
    ModerationStore, PostChange, PostFilter, PostStatus,
};
use board_application::queries::{CommentSort, PostSort};
use sea_orm::entity::prelude::*;
use sea_orm::{
    ActiveValue::Set, Condition, DatabaseConnection, FromQueryResult, PaginatorTrait, QueryOrder,
    QuerySelect, QueryTrait, TransactionTrait,
};
use serde_json::json;

use crate::db::{append_event, delete_comment};
use crate::read_db::active_authors;
use crate::tables::{comments, infra, ms, open_reports, post_reports, posts, visible};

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
    fn with(self, author_nickname: Option<String>, open_reports: u64) -> ModeratedPost {
        ModeratedPost {
            id: self.id,
            author_id: self.author_id,
            author_nickname,
            title: self.title,
            created_at_ms: ms(self.created_at),
            hidden_at_ms: self.hidden_at.map(ms),
            deleted_at_ms: self.deleted_at.map(ms),
            open_reports,
        }
    }
}

/// The open reports by post and reason, most of a reason first; deleted
/// posts are left out.
async fn report_reasons(
    db: &DatabaseConnection,
    rows: &[PostRow],
) -> Result<HashMap<String, Vec<(String, u64)>>, InfraError> {
    use post_reports::Column::{PostId, Reason};
    let kept = rows.iter().filter(|p| p.deleted_at.is_none());
    let ids: Vec<&str> = kept.map(|p| p.id.as_str()).collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, String, i64)> = open_reports()
        .select_only()
        .columns([PostId, Reason])
        .column_as(post_reports::Column::ReporterId.count(), "reports")
        .filter(PostId.is_in(ids))
        .group_by(PostId)
        .group_by(Reason)
        .into_tuple()
        .all(db)
        .await
        .map_err(infra)?;
    let mut found: HashMap<String, Vec<(String, u64)>> = HashMap::new();
    for (post_id, reason, reports) in rows {
        let reasons = found.entry(post_id).or_default();
        reasons.push((reason, reports.unsigned_abs()));
    }
    for reasons in found.values_mut() {
        reasons.sort_by(|(a, x), (b, y)| y.cmp(x).then_with(|| a.cmp(b)));
    }
    Ok(found)
}

fn count_all(reasons: &[(String, u64)]) -> u64 {
    reasons.iter().map(|(_, reports)| reports).sum()
}

/// Marks the post's open reports as dealt with. Returns how many there were.
async fn settle_reports<C: ConnectionTrait>(
    conn: &C,
    post_id: &str,
    now: TimeDateTimeWithTimeZone,
) -> Result<u64, InfraError> {
    let settled = post_reports::Entity::update_many()
        .col_expr(post_reports::Column::ResolvedAt, Expr::value(Some(now)))
        .filter(post_reports::Column::PostId.eq(post_id))
        .filter(post_reports::Column::ResolvedAt.is_null())
        .exec(conn)
        .await
        .map_err(infra)?;
    Ok(settled.rows_affected)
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
    async fn post(&self, id: &str) -> Result<Option<ModeratedPostDetail>, InfraError> {
        let found = posts::Entity::find_by_id(id)
            .one(&self.db)
            .await
            .map_err(infra)?;
        let Some(p) = found else {
            return Ok(None);
        };
        let mut names = active_authors(&self.db, [p.author_id.as_str()]).await?;
        let row = PostRow {
            id: p.id,
            author_id: p.author_id,
            title: p.title,
            created_at: p.created_at,
            hidden_at: p.hidden_at,
            deleted_at: p.deleted_at,
        };
        let name = names.remove(&row.author_id).map(|a| a.nickname);
        let report_reasons = report_reasons(&self.db, std::slice::from_ref(&row))
            .await?
            .remove(&row.id)
            .unwrap_or_default();
        Ok(Some(ModeratedPostDetail {
            post: row.with(name, count_all(&report_reasons)),
            content: p.content,
            report_reasons,
        }))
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
        if filter.reported {
            let reported = open_reports()
                .select_only()
                .column(post_reports::Column::PostId)
                .into_query();
            select = select
                .filter(Column::DeletedAt.is_null())
                .filter(Column::Id.in_subquery(reported));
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
        let names = active_authors(&self.db, rows.iter().map(|p| p.author_id.as_str())).await?;
        let reasons = report_reasons(&self.db, &rows).await?;
        let items = rows
            .into_iter()
            .map(|p| {
                let name = names.get(&p.author_id).map(|a| a.nickname.clone());
                let open = reasons.get(&p.id).map_or(0, |r| count_all(r));
                p.with(name, open)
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
            id: Set(post.id.clone()),
            updated_at: Set(now),
            ..Default::default()
        };
        let mut same_for_readers = false;
        let detail = match change {
            PostChange::Edit { title, content } => {
                let mut changed = Vec::new();
                if post.title != title.as_str() {
                    row.title = Set(title.as_str().to_string());
                    changed.push("title");
                }
                if post.content != content.as_str() {
                    row.content = Set(content.as_str().to_string());
                    changed.push("content");
                }
                if changed.is_empty() {
                    return Ok(true);
                }
                // Not the old text: the log can never be erased.
                json!({ "authorId": post.author_id, "changed": changed })
            }
            PostChange::Unhide(_) if post.hidden_at.is_none() => return Ok(true),
            PostChange::Hide(reason)
            | PostChange::Unhide(reason)
            | PostChange::DismissReports(reason) => {
                let reports = settle_reports(&txn, &post.id, now).await?;
                let hide = matches!(change, PostChange::Hide(_));
                same_for_readers = post.hidden_at.is_some() == hide;
                // Without open reports an administrator hid the post, or its
                // reporters were purged: dismissing must not show it.
                let dismissing = matches!(change, PostChange::DismissReports(_));
                if reports == 0 && (same_for_readers || dismissing) {
                    return Ok(true);
                }
                row.hidden_at = Set(hide.then_some(now));
                let mut detail = json!({ "reason": reason.as_str() });
                if reports > 0 {
                    detail["reports"] = reports.into();
                }
                detail
            }
            PostChange::Delete => {
                row.deleted_at = Set(Some(now));
                json!({ "authorId": post.author_id })
            }
        };
        if !same_for_readers {
            row.update(&txn).await.map_err(infra)?;
            // MySQL finds an id in any case, so the stored one is passed on.
            append_event(&txn, events.post_changed(&post.id)).await?;
        }
        record(&txn, actor_id, change.action(), &post.id, detail).await?;
        txn.commit().await.map_err(infra)?;
        Ok(true)
    }

    async fn comments(
        &self,
        filter: &CommentFilter,
        page: &PageRequest,
        sort: Sort<CommentSort>,
    ) -> Result<Page<ModeratedComment>, InfraError> {
        use comments::Column;
        let mut select = comments::Entity::find()
            .filter(within(Column::CreatedAt, &filter.period).map_err(infra)?);
        select = match filter.status {
            Some(CommentStatus::Visible) => select.filter(Column::DeletedAt.is_null()),
            Some(CommentStatus::Deleted) => select.filter(Column::DeletedAt.is_not_null()),
            None => select,
        };
        for (column, value) in [
            (Column::PostId, &filter.post_id),
            (Column::AuthorId, &filter.author_id),
        ] {
            if let Some(value) = value {
                select = select.filter(column.eq(value.as_str()));
            }
        }
        if let Some(text) = &filter.body {
            select = select.filter(contains(Column::Body, text));
        }
        let total = select.clone().count(&self.db).await.map_err(infra)?;
        let column = match sort.field {
            CommentSort::CreatedAt => Column::CreatedAt,
        };
        let order = blueprint_db::order(sort.direction);
        let rows = select
            .order_by(column, order.clone())
            .order_by(Column::Id, order)
            .offset(page.offset())
            .limit(page.limit())
            .all(&self.db)
            .await
            .map_err(infra)?;
        let names = active_authors(&self.db, rows.iter().map(|c| c.author_id.as_str())).await?;
        let items = rows
            .into_iter()
            .map(|c| ModeratedComment {
                author_nickname: names.get(&c.author_id).map(|a| a.nickname.clone()),
                id: c.id,
                post_id: c.post_id,
                author_id: c.author_id,
                body: c.body,
                created_at_ms: ms(c.created_at),
                deleted_at_ms: c.deleted_at.map(ms),
            })
            .collect();
        Ok(Page::new(items, page, total))
    }

    async fn delete_comment(&self, actor_id: &str, id: &str) -> Result<bool, InfraError> {
        let txn = self.db.begin().await.map_err(infra)?;
        // First, so a concurrent deletion waits and then finds nothing.
        if !delete_comment(&txn, id).await? {
            return Ok(false);
        }
        let comment = comments::Entity::find_by_id(id)
            .one(&txn)
            .await
            .map_err(infra)?
            .ok_or_else(|| InfraError(format!("comment {id} is gone")))?;
        let detail = json!({ "authorId": comment.author_id });
        record(&txn, actor_id, "comment.delete", &comment.id, detail).await?;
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
pub(crate) async fn record<C: ConnectionTrait>(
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
    use board_domain::{Content, Title};

    use super::*;
    use crate::db::{SeaOrmPostStore, testing};
    use crate::events::EnvelopeFactory;
    use crate::likes_db::SeaOrmLikeStore;
    use crate::members::testing::Members;
    use crate::search_db::SeaOrmPostSource;

    type Commands = BoardCommands<SeaOrmPostStore, EnvelopeFactory, Members, SeaOrmLikeStore>;

    fn board(db: &DatabaseConnection) -> (Commands, SeaOrmModerationStore) {
        (
            BoardCommands::new(
                SeaOrmPostStore::new(db.clone()),
                EnvelopeFactory,
                Members,
                SeaOrmLikeStore::new(db.clone()),
            ),
            SeaOrmModerationStore::new(db.clone()),
        )
    }

    fn hide() -> PostChange {
        PostChange::Hide(Reason::parse("spam").unwrap())
    }

    fn edit(title: &str, content: &str) -> PostChange {
        PostChange::Edit {
            title: Title::parse(title).unwrap(),
            content: Content::parse(content).unwrap(),
        }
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
            for c in [&unhide, &PostChange::Delete, &edit("new", "new")] {
                let failed = store.change_post("admin", &id, c, &EnvelopeFactory).await;
                assert!(failed.is_err(), "{}", t.backend);
            }
            let ModeratedPostDetail { post, content, .. } = store.post(&id).await.unwrap().unwrap();
            assert!(post.hidden_at_ms.is_some() && post.deleted_at_ms.is_none());
            assert_eq!((post.title.as_str(), content.as_str()), ("t", "c"));
            assert_eq!(outbox.pending(10).await.unwrap().len(), events);
            t.cleanup().await;
        }
    }

    #[tokio::test]
    async fn an_edit_records_what_changed_and_keeps_the_rest() {
        for t in testing::databases().await {
            let (cmd, store) = board(&t.db);
            let outbox = SeaOrmOutbox::new(t.db.clone());
            let id = cmd.create_post("author", "t", "c").await.unwrap();
            change(&store, &id, &hide()).await;
            let before = outbox.pending(10).await.unwrap().len();
            for c in [
                edit("t", "c"),
                edit("T", "c"),
                edit("T", "C"),
                edit("t2", "c2"),
            ] {
                assert!(change(&store, &id, &c).await, "{}", t.backend);
            }
            let events = outbox.pending(10).await.unwrap().len();
            assert_eq!(events - before, 3, "{}: none for the same text", t.backend);
            let filter = AuditFilter {
                action: Some("post.edit".into()),
                ..AuditFilter::default()
            };
            let log = store.audit(&filter, &PageRequest::default()).await.unwrap();
            let details: Vec<_> = log.items.iter().map(|e| e.detail.as_str()).collect();
            assert_eq!(
                details,
                [
                    r#"{"authorId":"author","changed":["title","content"]}"#,
                    r#"{"authorId":"author","changed":["content"]}"#,
                    r#"{"authorId":"author","changed":["title"]}"#,
                ],
                "{}",
                t.backend
            );
            let ModeratedPostDetail { post, content, .. } = store.post(&id).await.unwrap().unwrap();
            assert_eq!((post.title.as_str(), content.as_str()), ("t2", "c2"));
            assert_eq!(post.author_id, "author");
            assert!(post.hidden_at_ms.is_some(), "{}: still hidden", t.backend);

            change(&store, &id, &PostChange::Delete).await;
            assert!(!change(&store, &id, &edit("x", "y")).await);
            t.cleanup().await;
        }
    }

    #[tokio::test]
    async fn comments_are_found_by_status_post_author_and_text_and_deleted_once() {
        for t in testing::databases().await {
            let (cmd, store) = board(&t.db);
            let (p1, p2) = (
                cmd.create_post("a", "t", "c").await.unwrap(),
                cmd.create_post("a", "t", "c").await.unwrap(),
            );
            let mut ids = Vec::new();
            for (post, author, body) in [
                (&p1, "a", "100% Spam"),
                (&p1, "b", "100 spam"),
                (&p2, "b", "x"),
            ] {
                ids.push(cmd.add_comment(post, author, body).await.unwrap());
            }
            // A comment of a hidden post is still listed, and can be deleted.
            change(&store, &p2, &hide()).await;
            for want in [true, false] {
                let done = store.delete_comment("admin", &ids[2]).await;
                assert_eq!(done.unwrap(), want, "{}", t.backend);
            }
            let filter = AuditFilter {
                action: Some("comment.delete".into()),
                ..AuditFilter::default()
            };
            let log = store.audit(&filter, &PageRequest::default()).await.unwrap();
            assert_eq!(log.total_elements, 1, "{}", t.backend);
            assert_eq!(log.items[0].detail, r#"{"authorId":"b"}"#);

            let find = async |filter: CommentFilter| {
                let page = PageRequest::default();
                let sort = Sort::asc(CommentSort::CreatedAt);
                let found = store.comments(&filter, &page, sort).await.unwrap();
                assert_eq!(found.items.len() as u64, found.total_elements);
                let found: Vec<String> = found.items.into_iter().map(|c| c.id).collect();
                ids.iter().map(|id| found.contains(id)).collect::<Vec<_>>()
            };
            let all = CommentFilter::default;
            for (filter, want) in [
                (all(), [true; 3]),
                (
                    CommentFilter {
                        status: Some(CommentStatus::Visible),
                        ..all()
                    },
                    [true, true, false],
                ),
                (
                    CommentFilter {
                        status: Some(CommentStatus::Deleted),
                        ..all()
                    },
                    [false, false, true],
                ),
                (
                    CommentFilter {
                        post_id: Some(p1.clone()),
                        ..all()
                    },
                    [true, true, false],
                ),
                (
                    CommentFilter {
                        author_id: Some("b".into()),
                        ..all()
                    },
                    [false, true, true],
                ),
                (
                    CommentFilter {
                        body: Some(SearchText::parse("0% SPAM").unwrap()),
                        ..all()
                    },
                    [true, false, false],
                ),
            ] {
                let text = format!("{}: {filter:?}", t.backend);
                assert_eq!(find(filter).await, want, "{text}");
            }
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
