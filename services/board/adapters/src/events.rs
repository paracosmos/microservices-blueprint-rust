//! Event format of board events (the relay is [`blueprint_messaging::outbox`]),
//! the handler that keeps the author copy from user's member events, and the
//! handler that keeps the search index from board's own events.

use std::sync::Arc;

use blueprint_messaging::members::{MemberChanged, MemberStatus};
use blueprint_messaging::{EventEnvelope, EventHandler, HandleError, types};
use board_application::authors::{AuthorProfiles, AuthorService, AuthorSnapshot, AuthorStatus};
use board_application::search::{PostSource, SearchIndex, SearchService};
use board_application::{AppError, BoardEventFactory, OutboxEvent};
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

    /// board's copy of an author changed.
    pub fn author_changed(user_id: &str) -> OutboxEvent {
        outbox_event(&Self::envelope(
            types::AUTHOR_CHANGED,
            json!({ "userId": user_id }),
        ))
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

/// Keeps the search index from board's own post and author events; other
/// events are acknowledged and skipped. Reads the current state from the
/// database, so duplicates and reordering are harmless.
pub struct SearchIndexHandler<S, I> {
    search: Arc<SearchService<S, I>>,
}

impl<S, I> SearchIndexHandler<S, I> {
    pub fn new(search: Arc<SearchService<S, I>>) -> Self {
        Self { search }
    }
}

/// The id named `field` in the payload.
fn payload_id(event: &EventEnvelope, field: &str) -> Result<String, HandleError> {
    event.payload[field]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| HandleError::Reject(format!("{} without {field}", event.event_type)))
}

impl<S: PostSource, I: SearchIndex> EventHandler for SearchIndexHandler<S, I> {
    async fn handle(&self, event: &EventEnvelope) -> Result<(), HandleError> {
        let indexed = match event.event_type.as_str() {
            types::POST_CHANGED | types::AUTHOR_CHANGED if event.source != SOURCE => {
                return Err(HandleError::Reject(format!(
                    "board event from {:?}",
                    event.source
                )));
            }
            types::POST_CHANGED => {
                let id = payload_id(event, "postId")?;
                self.search.index_post(&id).await
            }
            types::AUTHOR_CHANGED => {
                let id = payload_id(event, "userId")?;
                self.search.index_author(&id).await.map(|_| ())
            }
            _ => return Ok(()),
        };
        // The database or the engine did not answer: try again later.
        indexed.map_err(|e| HandleError::Retry(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use blueprint_db::outbox::SeaOrmOutbox;
    use blueprint_messaging::outbox::relay_once;
    use blueprint_messaging::{EventPublisher, PublishError, streams};
    use board_application::BoardService;

    use super::*;
    use crate::db::{SeaOrmBoardRepository, testing};
    use crate::members::testing::Members;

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
        let repo = SeaOrmBoardRepository::new(db.clone());
        let outbox = SeaOrmOutbox::new(db);
        let svc = BoardService::new(repo.clone(), EnvelopeFactory, Members);
        let post = svc.create_post("author", "t", "c").await.unwrap();
        svc.add_comment(&post.id, "reader", "hi").await.unwrap();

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
        assert_eq!(sent[0].payload["postId"], post.id.as_str());
        assert_eq!(sent[1].event_type, types::COMMENT_CREATED);
        assert_eq!(sent[1].payload["postAuthorId"], "author");
    }

    #[tokio::test]
    async fn member_events_update_the_author_copy_and_bad_ones_are_rejected() {
        use crate::authors_db::SeaOrmAuthorProfiles;

        // given
        let db = testing::sqlite().await;
        let authors = Arc::new(AuthorService::new(SeaOrmAuthorProfiles::new(db)));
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
        assert_eq!(authors.nicknames(["u1"]).await.unwrap()["u1"], "kim");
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
        assert_eq!(authors.nicknames(["u1"]).await.unwrap()["u1"], "kim");
    }
}
