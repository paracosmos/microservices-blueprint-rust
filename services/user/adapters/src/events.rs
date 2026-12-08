//! Event handler: board events become member notifications.

use std::sync::Arc;

use blueprint_messaging::{EventEnvelope, EventHandler, HandleError, types};
use serde::Deserialize;
use user_application::{
    AppError, CommentCreated, NotificationRepository, NotificationService, UserRepository,
};

pub struct BoardEventHandler<N, R> {
    notifications: Arc<NotificationService<N, R>>,
}

impl<N, R> BoardEventHandler<N, R> {
    pub fn new(notifications: Arc<NotificationService<N, R>>) -> Self {
        Self { notifications }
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

impl<N: NotificationRepository, R: UserRepository> EventHandler for BoardEventHandler<N, R> {
    async fn handle(&self, event: &EventEnvelope) -> Result<(), HandleError> {
        if event.event_type != types::COMMENT_CREATED {
            // Not for this consumer; acknowledge and move on.
            return Ok(());
        }
        let p: CommentCreatedPayload = serde_json::from_value(event.payload.clone())
            .map_err(|e| HandleError::Reject(e.to_string()))?;
        self.notifications
            .on_comment_created(CommentCreated {
                event_id: event.event_id.clone(),
                post_id: p.post_id,
                comment_id: p.comment_id,
                post_author_id: p.post_author_id,
                commenter_id: p.commenter_id,
            })
            .await
            .map_err(|e| match e {
                AppError::Infra(msg) => HandleError::Retry(msg),
                other => HandleError::Reject(other.to_string()),
            })
    }
}
