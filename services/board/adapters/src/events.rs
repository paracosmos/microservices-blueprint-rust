//! Event format of board events (the relay is [`blueprint_messaging::outbox`]),
//! and the handler that keeps the author copy from user's member events.

use std::sync::Arc;

use blueprint_messaging::members::{MemberChanged, MemberStatus};
use blueprint_messaging::{EventEnvelope, EventHandler, HandleError, types};
use board_application::authors::{AuthorProfiles, AuthorService, AuthorSnapshot, AuthorStatus};
use board_application::{AppError, CommentEventFactory, OutboxEvent};
use board_domain::Comment;
use serde_json::json;

/// Builds envelopes in the shared JSON format. Payload carries ids only.
#[derive(Debug, Clone, Default)]
pub struct EnvelopeFactory;

impl CommentEventFactory for EnvelopeFactory {
    fn comment_created(&self, comment: &Comment, post_author_id: &str) -> OutboxEvent {
        let envelope = EventEnvelope::new(
            types::COMMENT_CREATED,
            "board",
            json!({
                "postId": comment.post_id,
                "commentId": comment.id,
                "postAuthorId": post_author_id,
                "commenterId": comment.author_id,
            }),
        );
        OutboxEvent {
            id: envelope.event_id.clone(),
            event_type: envelope.event_type.clone(),
            // Serializing a struct of strings and a json! value cannot fail.
            body: serde_json::to_string(&envelope).unwrap_or_default(),
        }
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
            1
        );
        assert_eq!(
            relay_once(&outbox, &rec, streams::BOARD_EVENTS)
                .await
                .unwrap(),
            0
        );
        let sent = rec.0.lock().unwrap();
        assert_eq!(sent[0].event_type, types::COMMENT_CREATED);
        assert_eq!(sent[0].payload["postAuthorId"], "author");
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
