//! Event format of board events (the relay is [`blueprint_messaging::outbox`]),
//! the handler that keeps the author copy from user's member events, and the
//! handler that keeps the search index from board's own post events.

use std::sync::Arc;

use blueprint_messaging::members::{MemberChanged, MemberStatus};
use blueprint_messaging::{EventEnvelope, EventHandler, HandleError, types};
use board_application::authors::{AuthorProfiles, AuthorService, AuthorSnapshot, AuthorStatus};
use board_application::commands::BoardEventFactory;
use board_application::search::{PostSource, SearchIndex, SearchService};
use board_application::{AppError, OutboxEvent};
use board_domain::Comment;
use serde_json::json;

/// Builds envelopes in the shared JSON format. Payload carries ids only.
#[derive(Debug, Clone, Default)]
pub struct EnvelopeFactory;

impl BoardEventFactory for EnvelopeFactory {
    fn comment_created(&self, comment: &Comment, post_author_id: &str) -> OutboxEvent {
        let envelope = Self::envelope(
            types::COMMENT_CREATED,
            json!({
                "postId": comment.post_id,
                "commentId": comment.id,
                "postAuthorId": post_author_id,
                "commenterId": comment.author_id,
            }),
        );
        outbox_event(&envelope)
    }

    fn post_changed(&self, post_id: &str) -> OutboxEvent {
        outbox_event(&EnvelopeFactory::envelope(
            types::POST_CHANGED,
            json!({ "postId": post_id }),
        ))
    }
}

impl EnvelopeFactory {
    fn envelope(event_type: &str, payload: serde_json::Value) -> EventEnvelope {
        EventEnvelope::new(event_type, SOURCE, payload)
    }
}

/// The `source` of every board event.
const SOURCE: &str = "board";

fn outbox_event(envelope: &EventEnvelope) -> OutboxEvent {
    OutboxEvent {
        id: envelope.event_id.clone(),
        event_type: envelope.event_type.clone(),
        // Serializing a struct of strings and a json! value cannot fail.
        body: serde_json::to_string(envelope).unwrap_or_default(),
    }
}

/// Applies `user.member.changed` from user to the author copy; other events
/// are acknowledged and skipped.
pub struct MemberEventHandler<P> {
    authors: Arc<AuthorService<P>>,
}

impl<P> MemberEventHandler<P> {
    pub fn new(authors: Arc<AuthorService<P>>) -> Self {
        Self { authors }
    }
}

impl<P: AuthorProfiles> EventHandler for MemberEventHandler<P> {
    async fn handle(&self, event: &EventEnvelope) -> Result<(), HandleError> {
        if event.event_type != types::MEMBER_CHANGED {
            return Ok(());
        }
        if event.source != "user" {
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
        if event.event_type != types::POST_CHANGED {
            return Ok(());
        }
        if event.source != SOURCE {
            return Err(HandleError::Reject(format!(
                "post event from {:?}",
                event.source
            )));
        }
        let id = event.payload["postId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| HandleError::Reject("post event without postId".into()))?;
        // The database or the engine did not answer: try again later.
        self.search
            .index_post(id)
            .await
            .map_err(|e| HandleError::Retry(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use blueprint_db::outbox::SeaOrmOutbox;
    use blueprint_messaging::outbox::relay_once;
    use blueprint_messaging::{EventPublisher, PublishError, streams};
    use board_application::commands::BoardCommands;

    use super::*;
    use crate::db::{SeaOrmPostStore, testing};
    use crate::members::testing::Members;
    use crate::read_db::active_nicknames;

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
        let cmd = BoardCommands::new(SeaOrmPostStore::new(db), EnvelopeFactory, Members);
        let post = cmd.create_post("author", "t", "c").await.unwrap();
        cmd.add_comment(&post, "reader", "hi").await.unwrap();

        let rec = Recorder::default();
        assert_eq!(
            relay_once(&outbox, &rec, streams::BOARD_EVENTS)
                .await
                .unwrap(),
            2,
            "the new post and the comment"
        );
        assert_eq!(
            relay_once(&outbox, &rec, streams::BOARD_EVENTS)
                .await
                .unwrap(),
            0
        );
        let sent = rec.0.lock().unwrap();
        assert_eq!(sent[0].event_type, types::POST_CHANGED);
        assert_eq!(sent[0].payload["postId"], post.as_str());
        assert_eq!(sent[1].event_type, types::COMMENT_CREATED);
        assert_eq!(sent[1].payload["postAuthorId"], "author");
    }

    #[tokio::test]
    async fn member_events_update_the_author_copy_and_bad_ones_are_rejected() {
        use crate::authors_db::SeaOrmAuthorProfiles;

        // given
        let db = testing::sqlite().await;
        let authors = Arc::new(AuthorService::new(SeaOrmAuthorProfiles::new(db.clone())));
        let handler = MemberEventHandler::new(authors.clone());
        let event =
            |payload: serde_json::Value| EventEnvelope::new(types::MEMBER_CHANGED, "user", payload);
        // when
        handler
            .handle(&event(
                json!({"userId": "u1", "nickname": "kim", "status": "active", "version": 1}),
            ))
            .await
            .unwrap();
        let other = EventEnvelope::new("user.something.else", "user", json!({}));
        handler.handle(&other).await.unwrap();
        // then
        assert_eq!(active_nicknames(&db, ["u1"]).await.unwrap()["u1"], "kim");
        let malformed = handler.handle(&event(json!({"userId": "u1"}))).await;
        assert!(matches!(malformed, Err(HandleError::Reject(_))));
        let inconsistent = handler
            .handle(&event(
                json!({"userId": "u1", "nickname": null, "status": "active", "version": 2}),
            ))
            .await;
        assert!(matches!(inconsistent, Err(HandleError::Reject(_))));
        let valid = json!({"userId": "u1", "nickname": "x", "status": "active", "version": 9});
        let forged = EventEnvelope::new(types::MEMBER_CHANGED, "board", valid);
        assert!(matches!(
            handler.handle(&forged).await,
            Err(HandleError::Reject(_))
        ));
        assert_eq!(active_nicknames(&db, ["u1"]).await.unwrap()["u1"], "kim");
    }
}
