//! Member events this service publishes, and the handler that turns board
//! events into member notifications.

use std::sync::Arc;
use std::time::Duration;

use blueprint_db::outbox::NewOutboxEvent;
use blueprint_messaging::{EventEnvelope, EventHandler, HandleError};
use user_application::{
    AppError, CommentCreated, MailService, Mailer, NotificationRepository, NotificationService,
    PushSender, PushService, PushSubscriptions, UserRepository,
};
use user_contracts::{MEMBER_CHANGED, MemberChanged};

use crate::push_http::log_report;

/// The outbox row of a `user.member.changed` event.
pub(crate) fn member_changed(snapshot: MemberChanged) -> Result<NewOutboxEvent, serde_json::Error> {
    let payload = serde_json::to_value(&snapshot)?;
    let envelope = EventEnvelope::new(MEMBER_CHANGED, user_contracts::SOURCE, payload);
    Ok(NewOutboxEvent {
        id: envelope.event_id.clone(),
        event_type: envelope.event_type.clone(),
        body: serde_json::to_string(&envelope)?,
    })
}

/// Longest wait for one notice mail or push, so a slow server cannot stall
/// the consumer.
const SEND_TIMEOUT: Duration = Duration::from_secs(15);

pub struct BoardEventHandler<N, R, M, S, P> {
    notifications: Arc<NotificationService<N, R>>,
    mail: Arc<MailService<R, M>>,
    push: Arc<PushService<S, P, R>>,
}

impl<N, R, M, S, P> BoardEventHandler<N, R, M, S, P> {
    pub fn new(
        notifications: Arc<NotificationService<N, R>>,
        mail: Arc<MailService<R, M>>,
        push: Arc<PushService<S, P, R>>,
    ) -> Self {
        Self {
            notifications,
            mail,
            push,
        }
    }
}

impl<N, R, M, S, P> EventHandler for BoardEventHandler<N, R, M, S, P>
where
    N: NotificationRepository,
    R: UserRepository,
    M: Mailer,
    S: PushSubscriptions,
    P: PushSender,
{
    async fn handle(&self, event: &EventEnvelope) -> Result<(), HandleError> {
        if event.event_type != board_contracts::COMMENT_CREATED {
            // Not for this consumer; acknowledge and move on.
            return Ok(());
        }
        let p: board_contracts::CommentCreated = serde_json::from_value(event.payload.clone())
            .map_err(|e| HandleError::Reject(e.to_string()))?;
        let e = CommentCreated {
            event_id: event.event_id.clone(),
            post_id: p.post_id,
            comment_id: p.comment_id,
            post_author_id: p.post_author_id,
            commenter_id: p.commenter_id,
        };
        let stored = self
            .notifications
            .on_comment_created(&e)
            .await
            .map_err(|e| match e {
                AppError::Infra(msg) => HandleError::Retry(msg),
                other => HandleError::Reject(other.to_string()),
            })?;
        // Mail and push are best effort and independent: the notification is
        // stored, and a retry would not send again, so a failure is only logged.
        if stored {
            let mail = tokio::time::timeout(SEND_TIMEOUT, self.mail.comment_notice(&e));
            let push = tokio::time::timeout(SEND_TIMEOUT, self.push.comment_notice(&e));
            let (mail, push) = tokio::join!(mail, push);
            match mail {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    tracing::error!(event_id = %e.event_id, error = %err, "comment notice mail not sent");
                }
                Err(_) => tracing::error!(event_id = %e.event_id, "comment notice mail timed out"),
            }
            match push {
                Ok(Ok(report)) => log_report(&e.post_author_id, &report),
                Ok(Err(err)) => {
                    tracing::error!(event_id = %e.event_id, error = %err, "comment notice push not sent");
                }
                Err(_) => tracing::error!(event_id = %e.event_id, "comment notice push timed out"),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use user_application::{SignUpConsents, UserService};
    use user_domain::Locale;

    use super::*;
    use crate::crypto::Argon2Hasher;
    use crate::db::{
        SeaOrmNotificationRepository, SeaOrmPushSubscriptions, SeaOrmUserRepository, testing,
    };
    use crate::mail::MailSender;
    use crate::webpush::WebPushSender;

    const COMMENT_CREATED: &str =
        include_str!("../../../board/contracts/tests/samples/comment_created.json");

    #[test]
    fn member_changed_sends_the_sample_payload() {
        for sample in [
            include_str!("../../contracts/tests/samples/member_changed.json"),
            include_str!("../../contracts/tests/samples/member_deleted.json"),
        ] {
            let payload: Value = serde_json::from_str(sample).unwrap();
            let row = member_changed(serde_json::from_value(payload.clone()).unwrap()).unwrap();
            let sent: EventEnvelope = serde_json::from_str(&row.body).unwrap();
            assert_eq!(row.event_type, "user.member.changed");
            assert_eq!(sent.event_type, row.event_type);
            assert_eq!(sent.source, "user");
            assert_eq!(sent.payload, payload);
        }
    }

    #[tokio::test]
    async fn a_comment_event_notifies_the_post_author_and_bad_ones_are_rejected() {
        // given
        let db = testing::sqlite().await;
        let users = || SeaOrmUserRepository::new(db.clone());
        let author = UserService::new(users(), Argon2Hasher)
            .sign_up(
                "kim@example.com",
                &uuid::Uuid::now_v7().to_string(),
                "kim",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        let notifications = Arc::new(NotificationService::new(
            SeaOrmNotificationRepository::new(db.clone()),
            users(),
        ));
        let handler = BoardEventHandler::new(
            notifications.clone(),
            Arc::new(MailService::new(users(), MailSender::Off, "")),
            Arc::new(PushService::new(
                SeaOrmPushSubscriptions::new(db.clone()),
                WebPushSender::Off,
                users(),
            )),
        );
        let mut payload: Value = serde_json::from_str(COMMENT_CREATED).unwrap();
        payload["postAuthorId"] = json!(author.id);
        let event = EventEnvelope::new("board.comment.created", "board", payload.clone());
        // when
        handler.handle(&event).await.unwrap();
        handler.handle(&event).await.unwrap();
        let other = EventEnvelope::new("board.post.changed", "board", payload.clone());
        handler.handle(&other).await.unwrap();
        // then
        let stored = notifications.latest(&author.id).await.unwrap();
        assert_eq!(stored.len(), 1, "once for an event handled twice");
        assert_eq!(stored[0].id, event.event_id);
        assert_eq!(
            serde_json::from_str::<Value>(&stored[0].payload_json).unwrap(),
            json!({"postId": "p1", "commentId": "c1"})
        );
        for field in ["postId", "commentId", "postAuthorId", "commenterId"] {
            let mut broken = payload.clone();
            broken.as_object_mut().unwrap().remove(field);
            let event = EventEnvelope::new("board.comment.created", "board", broken);
            let result = handler.handle(&event).await;
            assert!(
                matches!(result, Err(HandleError::Reject(_))),
                "without {field}"
            );
        }
    }
}
