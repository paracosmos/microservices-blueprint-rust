//! Member events this service publishes, and the handler that turns board
//! events into member notifications.

use std::sync::Arc;
use std::time::Duration;

use blueprint_db::outbox::NewOutboxEvent;
use blueprint_messaging::members::MemberChanged;
use blueprint_messaging::{EventEnvelope, EventHandler, HandleError, types};
use serde::Deserialize;
use user_application::{
    AppError, CommentCreated, MailService, Mailer, NotificationRepository, NotificationService,
    PushSender, PushService, PushSubscriptions, UserRepository,
};

use crate::push_http::log_report;

/// The outbox row of a `user.member.changed` event.
pub(crate) fn member_changed(snapshot: MemberChanged) -> Result<NewOutboxEvent, serde_json::Error> {
    let payload = serde_json::to_value(&snapshot)?;
    let envelope = EventEnvelope::new(types::MEMBER_CHANGED, "user", payload);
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommentCreatedPayload {
    post_id: String,
    comment_id: String,
    post_author_id: String,
    commenter_id: String,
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
        if event.event_type != types::COMMENT_CREATED {
            // Not for this consumer; acknowledge and move on.
            return Ok(());
        }
        let p: CommentCreatedPayload = serde_json::from_value(event.payload.clone())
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
