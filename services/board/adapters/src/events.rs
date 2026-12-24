//! Event format of board events (the relay is [`blueprint_messaging::outbox`]),
//! the handler that keeps the author copy from user's member events, and the
//! handler that keeps the search index from board's own post events.

use std::sync::Arc;

use blueprint_messaging::{EventEnvelope, EventHandler, HandleError};
use board_application::authors::{AuthorProfiles, AuthorService, AuthorSnapshot, AuthorStatus};
use board_application::commands::{BoardEventFactory, LikeStore};
use board_application::reports::ReportStore;
use board_application::search::{PostSource, SearchIndex, SearchService};
use board_application::{AppError, OutboxEvent};
use board_contracts::{COMMENT_CREATED, CommentCreated, POST_CHANGED, PostChanged};
use board_domain::Comment;
use serde_json::json;
use user_contracts::{MEMBER_CHANGED, MemberChanged, MemberStatus};

/// Builds envelopes in the shared JSON format. Payload carries ids only.
#[derive(Debug, Clone, Default)]
pub struct EnvelopeFactory;

impl BoardEventFactory for EnvelopeFactory {
    fn comment_created(&self, comment: &Comment, post_author_id: &str) -> OutboxEvent {
        let envelope = Self::envelope(
            COMMENT_CREATED,
            json!(CommentCreated {
                post_id: comment.post_id.clone(),
                comment_id: comment.id.clone(),
                post_author_id: post_author_id.to_string(),
                commenter_id: comment.author_id.clone(),
            }),
        );
        outbox_event(&envelope)
    }

    fn post_changed(&self, post_id: &str) -> OutboxEvent {
        outbox_event(&EnvelopeFactory::envelope(
            POST_CHANGED,
            json!(PostChanged {
                post_id: post_id.to_string()
            }),
        ))
    }
}

impl EnvelopeFactory {
    fn envelope(event_type: &str, payload: serde_json::Value) -> EventEnvelope {
        EventEnvelope::new(event_type, board_contracts::SOURCE, payload)
    }
}

fn outbox_event(envelope: &EventEnvelope) -> OutboxEvent {
    OutboxEvent {
        id: envelope.event_id.clone(),
        event_type: envelope.event_type.clone(),
        // Serializing a struct of strings and a json! value cannot fail.
        body: serde_json::to_string(envelope).unwrap_or_default(),
    }
}

/// Applies `user.member.changed` from user to the author copy and drops a
/// purged member's likes and reports; other events are acknowledged and skipped.
pub struct MemberEventHandler<P, L, R> {
    authors: Arc<AuthorService<P, L, R>>,
}

impl<P, L, R> MemberEventHandler<P, L, R> {
    pub fn new(authors: Arc<AuthorService<P, L, R>>) -> Self {
        Self { authors }
    }
}

impl<P: AuthorProfiles, L: LikeStore, R: ReportStore> EventHandler for MemberEventHandler<P, L, R> {
    async fn handle(&self, event: &EventEnvelope) -> Result<(), HandleError> {
        if event.event_type != MEMBER_CHANGED {
            return Ok(());
        }
        if event.source != user_contracts::SOURCE {
            return Err(HandleError::Reject(format!(
                "member event from {:?}",
                event.source
            )));
        }
        let p: MemberChanged = serde_json::from_value(event.payload.clone())
            .map_err(|e| HandleError::Reject(e.to_string()))?;
        let snapshot = AuthorSnapshot {
            user_id: p.user_id,
            nickname: p.nickname,
            avatar_url: p.avatar_url,
            status: match p.status {
                MemberStatus::Active => AuthorStatus::Active,
                MemberStatus::Withdrawn => AuthorStatus::Withdrawn,
                MemberStatus::Deleted => AuthorStatus::Deleted,
            },
            version: p.version,
        };
        self.authors
            .apply(snapshot)
            .await
            .map(|_| ())
            .map_err(|e| match e {
                AppError::Infra(msg) => HandleError::Retry(msg),
                other => HandleError::Reject(other.to_string()),
            })
    }
}

/// Keeps the search index from board's own post events; other events are
/// acknowledged and skipped. Reads the current state from the database, so
/// duplicates are harmless. The `source` check is a label, not
/// authentication: only board may publish to `board.events` (broker
/// permissions).
pub struct SearchIndexHandler<S, I> {
    search: Arc<SearchService<S, I>>,
}

impl<S, I> SearchIndexHandler<S, I> {
    pub fn new(search: Arc<SearchService<S, I>>) -> Self {
        Self { search }
    }
}

impl<S: PostSource, I: SearchIndex> EventHandler for SearchIndexHandler<S, I> {
    async fn handle(&self, event: &EventEnvelope) -> Result<(), HandleError> {
        if event.event_type != POST_CHANGED {
            return Ok(());
        }
        if event.source != board_contracts::SOURCE {
            return Err(HandleError::Reject(format!(
                "post event from {:?}",
                event.source
            )));
        }
        let p: PostChanged = serde_json::from_value(event.payload.clone())
            .map_err(|e| HandleError::Reject(e.to_string()))?;
        if p.post_id.is_empty() {
            return Err(HandleError::Reject(
                "post event with an empty postId".into(),
            ));
        }
        // The database or the engine did not answer: try again later.
        self.search
            .index_post(&p.post_id)
            .await
            .map_err(|e| HandleError::Retry(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use blueprint_db::outbox::SeaOrmOutbox;
    use blueprint_messaging::outbox::relay_once;
    use blueprint_messaging::{EventPublisher, PublishError};
    use board_application::InfraError;
    use board_application::commands::BoardCommands;
    use board_application::search::PostDocument;
    use board_domain::CommentBody;

    use super::*;
    use crate::db::{SeaOrmPostStore, testing};
    use crate::members::testing::Members;
    use crate::read_db::active_authors;
    use crate::search_db::SeaOrmPostSource;

    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<EventEnvelope>>>);

    impl EventPublisher for Recorder {
        async fn publish(&self, _stream: &str, event: &EventEnvelope) -> Result<(), PublishError> {
            self.0.lock().unwrap().push(event.clone());
            Ok(())
        }
    }

    #[tokio::test]
    async fn relay_publishes_the_comment_event_once() {
        let db = testing::sqlite().await;
        let outbox = SeaOrmOutbox::new(db.clone());
        let cmd = BoardCommands::new(
            SeaOrmPostStore::new(db.clone()),
            EnvelopeFactory,
            Members,
            crate::likes_db::SeaOrmLikeStore::new(db),
        );
        let post = cmd.create_post("author", "t", "c").await.unwrap();
        cmd.add_comment(&post, "reader", "hi").await.unwrap();

        let rec = Recorder::default();
        assert_eq!(
            relay_once(&outbox, &rec, board_contracts::STREAM)
                .await
                .unwrap(),
            2,
            "the new post and the comment"
        );
        assert_eq!(
            relay_once(&outbox, &rec, board_contracts::STREAM)
                .await
                .unwrap(),
            0
        );
        let sent = rec.0.lock().unwrap();
        assert_eq!(sent[0].event_type, POST_CHANGED);
        assert_eq!(sent[0].payload["postId"], post.as_str());
        assert_eq!(sent[1].event_type, COMMENT_CREATED);
        assert_eq!(sent[1].payload["postAuthorId"], "author");
    }

    #[tokio::test]
    async fn member_events_update_the_author_copy_and_bad_ones_are_rejected() {
        use crate::authors_db::SeaOrmAuthorProfiles;

        // given
        let db = testing::sqlite().await;
        let authors = Arc::new(AuthorService::new(
            SeaOrmAuthorProfiles::new(db.clone()),
            crate::likes_db::SeaOrmLikeStore::new(db.clone()),
            crate::reports_db::SeaOrmReportStore::new(db.clone()),
        ));
        let handler = MemberEventHandler::new(authors.clone());
        let event =
            |payload: serde_json::Value| EventEnvelope::new(MEMBER_CHANGED, "user", payload);
        // when
        handler
            .handle(&event(
                json!({"userId": "u1", "nickname": "kim", "avatarUrl": "https://photos.test/1",
                    "status": "active", "version": 1}),
            ))
            .await
            .unwrap();
        let stored = active_authors(&db, ["u1"]).await.unwrap();
        assert_eq!(
            stored["u1"].avatar_url.as_deref(),
            Some("https://photos.test/1")
        );
        handler
            .handle(&event(
                json!({"userId": "u1", "nickname": "kim", "status": "active", "version": 2}),
            ))
            .await
            .unwrap();
        let stored = active_authors(&db, ["u1"]).await.unwrap();
        assert_eq!(stored["u1"].avatar_url, None, "the newer event has none");
        let other = EventEnvelope::new("user.something.else", "user", json!({}));
        handler.handle(&other).await.unwrap();
        // then
        assert_eq!(
            active_authors(&db, ["u1"]).await.unwrap()["u1"].nickname,
            "kim"
        );
        let malformed = handler.handle(&event(json!({"userId": "u1"}))).await;
        assert!(matches!(malformed, Err(HandleError::Reject(_))));
        let inconsistent = handler
            .handle(&event(
                json!({"userId": "u1", "nickname": null, "status": "active", "version": 3}),
            ))
            .await;
        assert!(matches!(inconsistent, Err(HandleError::Reject(_))));
        let valid = json!({"userId": "u1", "nickname": "x", "status": "active", "version": 9});
        let forged = EventEnvelope::new(MEMBER_CHANGED, "board", valid);
        assert!(matches!(
            handler.handle(&forged).await,
            Err(HandleError::Reject(_))
        ));
        assert_eq!(
            active_authors(&db, ["u1"]).await.unwrap()["u1"].nickname,
            "kim"
        );
    }

    fn sent(event: &OutboxEvent) -> EventEnvelope {
        serde_json::from_str(&event.body).unwrap()
    }

    #[test]
    fn board_events_send_the_sample_payloads() {
        let comment = Comment {
            id: "c1".into(),
            post_id: "p1".into(),
            author_id: "u2".into(),
            body: CommentBody::parse("hi").unwrap(),
            created_at_ms: 0,
        };
        for (event, event_type, sample) in [
            (
                EnvelopeFactory.comment_created(&comment, "u1"),
                "board.comment.created",
                include_str!("../../contracts/tests/samples/comment_created.json"),
            ),
            (
                EnvelopeFactory.post_changed("p1"),
                "board.post.changed",
                include_str!("../../contracts/tests/samples/post_changed.json"),
            ),
        ] {
            let envelope = sent(&event);
            assert_eq!(event.event_type, event_type);
            assert_eq!(envelope.event_type, event_type);
            assert_eq!(envelope.source, "board");
            let payload: serde_json::Value = serde_json::from_str(sample).unwrap();
            assert_eq!(envelope.payload, payload);
        }
    }

    /// Records the ids written and removed.
    #[derive(Clone, Default)]
    struct Index(Arc<Mutex<Vec<String>>>);

    impl SearchIndex for Index {
        async fn upsert(&self, docs: &[PostDocument]) -> Result<(), InfraError> {
            let ids = docs.iter().map(|d| format!("+{}", d.id));
            self.0.lock().unwrap().extend(ids);
            Ok(())
        }
        async fn remove(&self, ids: &[String]) -> Result<(), InfraError> {
            let ids = ids.iter().map(|id| format!("-{id}"));
            self.0.lock().unwrap().extend(ids);
            Ok(())
        }
        async fn search(
            &self,
            _: &blueprint_query::SearchText,
            _: &blueprint_query::PageRequest,
            _: &blueprint_query::Period,
        ) -> Result<(Vec<String>, u64), InfraError> {
            unreachable!()
        }
        async fn begin_rebuild(&self) -> Result<String, InfraError> {
            unreachable!()
        }
        async fn backfill(&self, _: &[PostDocument]) -> Result<(), InfraError> {
            unreachable!()
        }
        async fn finish_rebuild(&self, _: &str) -> Result<(), InfraError> {
            unreachable!()
        }
        async fn abort_rebuild(&self, _: &str) -> Result<(), InfraError> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn post_events_update_the_index_and_bad_ones_are_rejected() {
        // given
        let db = testing::sqlite().await;
        let post = BoardCommands::new(
            SeaOrmPostStore::new(db.clone()),
            EnvelopeFactory,
            Members,
            crate::likes_db::SeaOrmLikeStore::new(db.clone()),
        )
        .create_post("author", "t", "c")
        .await
        .unwrap();
        let index = Index::default();
        let search = SearchService::new(SeaOrmPostSource::new(db), index.clone());
        let handler = SearchIndexHandler::new(Arc::new(search));
        // when
        handler
            .handle(&sent(&EnvelopeFactory.post_changed(&post)))
            .await
            .unwrap();
        handler
            .handle(&sent(&EnvelopeFactory.post_changed("gone")))
            .await
            .unwrap();
        let other = EventEnvelope::new("board.something.else", "board", json!({}));
        handler.handle(&other).await.unwrap();
        // then
        let written = [format!("+{post}"), "-gone".to_string()];
        assert_eq!(*index.0.lock().unwrap(), written);
        for (source, payload) in [
            ("board", json!({})),
            ("board", json!({"postId": ""})),
            ("board", json!({"postId": 1})),
            ("user", json!({"postId": post})),
        ] {
            let event = EventEnvelope::new("board.post.changed", source, payload);
            let result = handler.handle(&event).await;
            assert!(
                matches!(result, Err(HandleError::Reject(_))),
                "{source} {}",
                event.payload
            );
        }
        assert_eq!(index.0.lock().unwrap().len(), 2, "nothing written");
    }
}
