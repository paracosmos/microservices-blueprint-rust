//! SeaORM implementation of [`ReportStore`]. Reports of one post take turns
//! on its row lock, so each counts the ones before it.

use std::num::NonZeroU64;

use board_application::AppError;
use board_application::commands::BoardEventFactory;
use board_application::reports::{ReportOutcome, ReportStore};
use board_domain::ReportReason;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, DatabaseConnection, PaginatorTrait, QuerySelect};

use crate::db::{append_event, begin_bounded, lock_timed_out};
use crate::tables::{infra, open_reports, post_reports, posts, visible_posts};

#[derive(Clone)]
pub struct SeaOrmReportStore {
    db: DatabaseConnection,
}

impl SeaOrmReportStore {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

impl SeaOrmReportStore {
    async fn report_in<F: BoardEventFactory>(
        &self,
        post_id: &str,
        reporter_id: &str,
        reason: ReportReason,
        hide_threshold: NonZeroU64,
        events: &F,
    ) -> Result<ReportOutcome, DbErr> {
        let txn = begin_bounded(&self.db).await?;
        // First in the transaction, so that MySQL counts what was committed before the lock.
        let locked: Option<(String, String)> = visible_posts()
            .select_only()
            .columns([posts::Column::Id, posts::Column::AuthorId])
            .filter(posts::Column::Id.eq(post_id))
            .lock_exclusive()
            .into_tuple()
            .one(&txn)
            .await?;
        // MySQL finds an id in any case, so the stored one is used from here on.
        let Some((id, author_id)) = locked else {
            return Ok(ReportOutcome::NotFound);
        };
        if author_id == reporter_id {
            return Ok(ReportOutcome::OwnPost);
        }
        let key = (id.clone(), reporter_id.to_string());
        if post_reports::Entity::find_by_id(key)
            .one(&txn)
            .await?
            .is_some()
        {
            return Ok(ReportOutcome::Reported);
        }
        let now = blueprint_db::now();
        post_reports::ActiveModel {
            post_id: Set(id.clone()),
            reporter_id: Set(reporter_id.to_string()),
            reason: Set(reason.as_str().to_string()),
            created_at: Set(now),
            resolved_at: Set(None),
        }
        .insert(&txn)
        .await?;
        let open = open_reports()
            .filter(post_reports::Column::PostId.eq(&id))
            .count(&txn)
            .await?;
        if open >= hide_threshold.get() {
            posts::ActiveModel {
                id: Set(id.clone()),
                updated_at: Set(now),
                hidden_at: Set(Some(now)),
                ..Default::default()
            }
            .update(&txn)
            .await?;
            append_event(&txn, events.post_changed(&id))
                .await
                .map_err(|e| DbErr::Custom(e.0))?;
        }
        txn.commit().await?;
        Ok(ReportOutcome::Reported)
    }
}

impl ReportStore for SeaOrmReportStore {
    async fn report<F: BoardEventFactory>(
        &self,
        post_id: &str,
        reporter_id: &str,
        reason: ReportReason,
        hide_threshold: NonZeroU64,
        events: &F,
    ) -> Result<ReportOutcome, AppError> {
        self.report_in(post_id, reporter_id, reason, hide_threshold, events)
            .await
            .map_err(|e| {
                if lock_timed_out(&e) {
                    AppError::Busy
                } else {
                    infra(e).into()
                }
            })
    }

    async fn forget_member(&self, user_id: &str) -> Result<u64, AppError> {
        let removed = post_reports::Entity::delete_many()
            .filter(post_reports::Column::ReporterId.eq(user_id))
            .exec(&self.db)
            .await
            .map_err(infra)?;
        Ok(removed.rows_affected)
    }
}

#[cfg(test)]
mod tests {
    use blueprint_db::outbox::SeaOrmOutbox;
    use blueprint_db::testing::TestDb;
    use blueprint_messaging::outbox::OutboxStore;
    use blueprint_query::audit::{AuditFilter, Reason};
    use blueprint_query::{PageRequest, Sort};
    use board_application::moderation::{ModerationStore, PostChange, PostFilter};
    use board_application::queries::PostSort;
    use board_domain::{Content, Title};
    use sea_orm::TransactionTrait;

    use super::*;
    use crate::admin_db::SeaOrmModerationStore;
    use crate::db::{SeaOrmPostStore, testing};
    use crate::events::EnvelopeFactory;
    use board_application::commands::PostStore;

    const THREE: NonZeroU64 = NonZeroU64::new(3).unwrap();

    struct Board {
        db: DatabaseConnection,
        reports: SeaOrmReportStore,
        admin: SeaOrmModerationStore,
        backend: &'static str,
    }

    impl Board {
        fn on(t: &TestDb) -> Self {
            Self {
                db: t.db.clone(),
                reports: SeaOrmReportStore::new(t.db.clone()),
                admin: SeaOrmModerationStore::new(t.db.clone()),
                backend: t.backend,
            }
        }

        async fn post(&self) -> String {
            let (title, content) = (Title::parse("t").unwrap(), Content::parse("c").unwrap());
            SeaOrmPostStore::new(self.db.clone())
                .insert_post("author", title, content, &EnvelopeFactory)
                .await
                .unwrap()
        }

        async fn report(&self, id: &str, by: &str, reason: ReportReason) -> ReportOutcome {
            self.reports
                .report(id, by, reason, THREE, &EnvelopeFactory)
                .await
                .unwrap()
        }

        async fn spam(&self, id: &str, members: &[&str]) {
            for by in members {
                let outcome = self.report(id, by, ReportReason::Spam).await;
                assert_eq!(outcome, ReportOutcome::Reported, "{} {by}", self.backend);
            }
        }

        async fn decide(&self, id: &str, decision: fn(Reason) -> PostChange) {
            let change = decision(Reason::parse("seen").unwrap());
            let found = self
                .admin
                .change_post("admin", id, &change, &EnvelopeFactory);
            assert!(found.await.unwrap());
        }

        /// Whether the post is hidden, and its open reports.
        async fn state(&self, id: &str) -> (bool, u64) {
            let seen = self.admin.post(id).await.unwrap().unwrap().post;
            (seen.hidden_at_ms.is_some(), seen.open_reports)
        }

        async fn events(&self) -> usize {
            let outbox = SeaOrmOutbox::new(self.db.clone());
            outbox.pending(100).await.unwrap().len()
        }

        async fn audit(&self) -> Vec<(String, String)> {
            let all = PageRequest::default();
            let log = self.admin.audit(&AuditFilter::default(), &all).await;
            let entries = log.unwrap().items.into_iter();
            entries.map(|e| (e.action, e.detail)).collect()
        }

        async fn reported(&self) -> Vec<(String, u64)> {
            let filter = PostFilter {
                reported: true,
                ..PostFilter::default()
            };
            let sort = Sort::asc(PostSort::CreatedAt);
            let page = PageRequest::default();
            let found = self.admin.posts(&filter, &page, sort).await.unwrap();
            assert_eq!(found.items.len() as u64, found.total_elements);
            let items = found.items.into_iter();
            items.map(|p| (p.id, p.open_reports)).collect()
        }
    }

    #[tokio::test]
    async fn the_third_member_hides_the_post_once() {
        for t in testing::databases().await {
            let b = Board::on(&t);
            let id = b.post().await;
            let before = b.events().await;
            b.spam(&id, &["u1", "u2", "u1", "u2"]).await;
            assert_eq!(b.state(&id).await, (false, 2), "{}", t.backend);
            assert_eq!(b.events().await, before);
            assert_eq!(
                b.report(&id, "author", ReportReason::Other).await,
                ReportOutcome::OwnPost
            );
            b.spam(&id, &["u3"]).await;
            assert_eq!(b.state(&id).await, (true, 3), "{}", t.backend);
            assert_eq!(b.events().await, before + 1, "the index drops the post");
            for id in [id.as_str(), "missing"] {
                let late = b.report(id, "u4", ReportReason::Spam).await;
                assert_eq!(late, ReportOutcome::NotFound, "{}", t.backend);
            }
            assert!(b.audit().await.is_empty(), "no administrator acted");
            t.cleanup().await;
        }
    }

    #[tokio::test]
    async fn a_restored_post_needs_three_new_members() {
        for t in testing::databases().await {
            let b = Board::on(&t);
            for restore in [PostChange::Unhide, PostChange::DismissReports] {
                let id = b.post().await;
                b.spam(&id, &["u1", "u2", "u3"]).await;
                let events = b.events().await;
                b.decide(&id, restore).await;
                assert_eq!(b.events().await, events + 1, "{}", t.backend);
                assert_eq!(b.state(&id).await, (false, 0), "{}", t.backend);
                b.spam(&id, &["u1", "u2", "u3", "u4", "u5"]).await;
                assert_eq!(b.state(&id).await, (false, 2), "{}", t.backend);
                b.spam(&id, &["u6"]).await;
                assert_eq!(b.state(&id).await, (true, 3), "{}", t.backend);
            }
            t.cleanup().await;
        }
    }

    #[tokio::test]
    async fn keeping_a_post_as_it_is_settles_its_reports_once() {
        for t in testing::databases().await {
            let b = Board::on(&t);
            let (hidden, shown) = (b.post().await, b.post().await);
            b.spam(&hidden, &["u1", "u2", "u3"]).await;
            b.spam(&shown, &["u1"]).await;
            b.decide(&shown, PostChange::Unhide).await;
            assert_eq!(b.state(&shown).await, (false, 1), "{}", t.backend);
            let events = b.events().await;
            let hidden_at = b
                .admin
                .post(&hidden)
                .await
                .unwrap()
                .unwrap()
                .post
                .hidden_at_ms;
            for _ in 0..2 {
                b.decide(&hidden, PostChange::Hide).await;
                b.decide(&shown, PostChange::DismissReports).await;
            }
            assert_eq!(b.state(&hidden).await, (true, 0), "{}", t.backend);
            assert_eq!(b.state(&shown).await, (false, 0), "{}", t.backend);
            let kept = b.admin.post(&hidden).await.unwrap().unwrap().post;
            assert_eq!(kept.hidden_at_ms, hidden_at, "{}", t.backend);
            assert_eq!(b.events().await, events, "everyone sees the same as before");
            let entry = |action: &str, reports: u64| {
                let detail = format!(r#"{{"reason":"seen","reports":{reports}}}"#);
                (action.to_string(), detail)
            };
            assert_eq!(
                b.audit().await,
                [entry("post.dismiss_reports", 1), entry("post.hide", 3)],
                "{}",
                t.backend
            );
            t.cleanup().await;
        }
    }

    #[tokio::test]
    async fn dismissing_late_does_not_show_what_another_admin_hid() {
        for t in testing::databases().await {
            let b = Board::on(&t);
            let id = b.post().await;
            b.spam(&id, &["u1"]).await;
            b.decide(&id, PostChange::Hide).await;
            b.decide(&id, PostChange::DismissReports).await;
            assert_eq!(b.state(&id).await, (true, 0), "{}", t.backend);
            assert_eq!(b.audit().await.len(), 1, "{}", t.backend);
            t.cleanup().await;
        }
    }

    #[tokio::test]
    async fn a_locked_post_answers_busy_on_postgresql() {
        for t in testing::databases().await {
            if t.backend == "postgresql" {
                let b = Board::on(&t);
                let id = b.post().await;
                let db = testing::pool(&t.db, 2).await;
                let holder = db.begin().await.unwrap();
                let lock = posts::Entity::find_by_id(&id).lock_exclusive();
                lock.one(&holder).await.unwrap();
                let refused = SeaOrmReportStore::new(db.clone())
                    .report(&id, "u1", ReportReason::Spam, THREE, &EnvelopeFactory)
                    .await;
                assert!(matches!(refused, Err(AppError::Busy)), "{refused:?}");
                holder.rollback().await.unwrap();
                assert_eq!(b.state(&id).await, (false, 0));
            }
            t.cleanup().await;
        }
    }

    #[tokio::test]
    async fn administrators_find_open_reports_and_their_reasons() {
        for t in testing::databases().await {
            let b = Board::on(&t);
            let mut ids = Vec::new();
            for _ in 0..4 {
                ids.push(b.post().await);
            }
            for (by, reason) in [
                ("u1", ReportReason::Other),
                ("u2", ReportReason::Spam),
                ("u3", ReportReason::Abuse),
            ] {
                b.report(&ids[0], by, reason).await;
            }
            b.spam(&ids[1], &["u1"]).await;
            b.decide(&ids[1], PostChange::DismissReports).await;
            b.spam(&ids[2], &["u1"]).await;
            let gone = b
                .admin
                .change_post("admin", &ids[2], &PostChange::Delete, &EnvelopeFactory);
            assert!(gone.await.unwrap());

            assert_eq!(b.reported().await, [(ids[0].clone(), 3)], "{}", t.backend);
            let deleted = b.admin.post(&ids[2]).await.unwrap().unwrap();
            assert_eq!(deleted.post.open_reports, 0, "nothing left to decide");
            assert!(deleted.report_reasons.is_empty());
            let seen = b.admin.post(&ids[0]).await.unwrap().unwrap();
            let reasons: Vec<_> = seen
                .report_reasons
                .iter()
                .map(|(reason, n)| (reason.as_str(), *n))
                .collect();
            assert_eq!(reasons, [("abuse", 1), ("other", 1), ("spam", 1)]);

            b.spam(&ids[3], &["u1", "u2"]).await;
            b.report(&ids[3], "u3", ReportReason::Abuse).await;
            let seen = b.admin.post(&ids[3]).await.unwrap().unwrap();
            let want = [("spam".to_string(), 2), ("abuse".to_string(), 1)];
            assert_eq!(seen.report_reasons, want, "{}", t.backend);
            t.cleanup().await;
        }
    }

    #[tokio::test]
    async fn a_purged_members_reports_are_removed() {
        for t in testing::databases().await {
            let b = Board::on(&t);
            let (first, second) = (b.post().await, b.post().await);
            b.spam(&first, &["u1", "u2", "u3"]).await;
            b.spam(&second, &["u1"]).await;
            for want in [2, 0] {
                let removed = b.reports.forget_member("u1").await.unwrap();
                assert_eq!(removed, want, "{}", t.backend);
            }
            assert_eq!(
                b.state(&first).await,
                (true, 2),
                "{}: hidden still",
                t.backend
            );
            assert_eq!(b.state(&second).await, (false, 0), "{}", t.backend);
            t.cleanup().await;
        }
    }

    #[tokio::test]
    async fn reports_at_once_are_all_counted() {
        for t in testing::databases().await {
            if t.backend == "sqlite" {
                continue; // One writer at a time.
            }
            let b = Board::on(&t);
            let id = b.post().await;
            let db = testing::pool(&t.db, 6).await;
            let store = SeaOrmReportStore::new(db);
            let before = b.events().await;
            // One member twice, and exactly three members in all.
            let mut tasks = Vec::new();
            for by in ["u1", "u1", "u2", "u3"] {
                let (store, id) = (store.clone(), id.clone());
                tasks.push(tokio::spawn(async move {
                    let reason = ReportReason::Spam;
                    store.report(&id, by, reason, THREE, &EnvelopeFactory).await
                }));
            }
            for task in tasks {
                task.await.unwrap().unwrap();
            }
            assert_eq!(b.state(&id).await, (true, 3), "{}", t.backend);
            assert_eq!(b.events().await, before + 1, "{}", t.backend);
            drop(store);
            t.cleanup().await;
        }
    }
}
