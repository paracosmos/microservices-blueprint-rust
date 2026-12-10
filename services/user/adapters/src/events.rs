//! Event handler: board events become member notifications.

use std::sync::Arc;

use blueprint_messaging::{EventEnvelope, EventHandler, HandleError, types};
use serde::Deserialize;
use user_application::{
    AppError, CommentCreated, MailService, Mailer, NotificationRepository, NotificationService,
    UserRepository,
};

pub struct BoardEventHandler<N, R, M> {
    notifications: Arc<NotificationService<N, R>>,
    mail: Arc<MailService<R, M>>,
}

impl<N, R, M> BoardEventHandler<N, R, M> {
    pub fn new(
        notifications: Arc<NotificationService<N, R>>,
        mail: Arc<MailService<R, M>>,
    ) -> Self {
        Self {
            notifications,
            mail,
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

impl<N: NotificationRepository, R: UserRepository, M: Mailer> EventHandler
    for BoardEventHandler<N, R, M>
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
        // Mail is best effort: the notification is stored, and a retry would
        // not send again, so a failed send is only logged.
        if stored && let Err(err) = self.mail.comment_notice(&e).await {
            tracing::error!(event_id = %e.event_id, error = %err, "comment notice mail not sent");
        }
        Ok(())
    }
}
