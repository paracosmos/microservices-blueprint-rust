//! Event format and the outbox relay.

use std::time::Duration;

use blueprint_core::shutdown::Shutdown;
use blueprint_messaging::{EventEnvelope, EventPublisher, streams, types};
use board_application::{CommentEventFactory, OutboxEvent, OutboxStore};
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

/// Polls the outbox and publishes pending events in order.
///
/// At least once: if publishing succeeds but marking fails, the event is
/// published again later; consumers deduplicate by event id. With several
/// board instances each relay may publish the same row; that is also
/// covered by consumer idempotency (a row lock such as
/// `FOR UPDATE SKIP LOCKED` would avoid the duplicates; left as an exercise).
///
/// Once an hour it also deletes rows published more than `keep` ago, so the
/// table holds only recent history.
pub async fn run_relay<S: OutboxStore, P: EventPublisher>(
    store: S,
    publisher: P,
    every: Duration,
    keep: Duration,
    shutdown: Shutdown,
) {
    let stop = shutdown.wait();
    tokio::pin!(stop);
    let mut tick = tokio::time::interval(every);
    let mut purge = tokio::time::interval(Duration::from_secs(3600));
    loop {
        tokio::select! {
            () = &mut stop => break,
            _ = tick.tick() => {
                if let Err(e) = relay_once(&store, &publisher).await {
                    tracing::warn!(error = %e, "outbox relay failed, will retry");
                }
            }
            _ = purge.tick() => match store.purge_published(keep).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(count = n, "purged published outbox rows"),
                Err(e) => tracing::warn!(error = %e.0, "purging the outbox failed"),
            },
        }
    }
    // Last pass so events written just before shutdown are not delayed.
    let _ = relay_once(&store, &publisher).await;
}

pub async fn relay_once<S: OutboxStore, P: EventPublisher>(
    store: &S,
    publisher: &P,
) -> Result<usize, String> {
    let events = store.pending(100).await.map_err(|e| e.0)?;
    let mut done = Vec::with_capacity(events.len());
    for e in &events {
        let envelope: EventEnvelope = match serde_json::from_str(&e.body) {
            Ok(env) => env,
            Err(err) => {
                tracing::error!(id = %e.id, error = %err, "outbox row is not a valid envelope, skipping");
                done.push(e.id.clone());
                continue;
            }
        };
        if let Err(err) = publisher.publish(streams::BOARD_EVENTS, &envelope).await {
            // Keep order: stop at the first failure.
            store.mark_published(&done).await.map_err(|e| e.0)?;
            return Err(err.to_string());
        }
        done.push(e.id.clone());
    }
    store.mark_published(&done).await.map_err(|e| e.0)?;
    Ok(done.len())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use blueprint_messaging::PublishError;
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
    async fn relay_publishes_once() {
        let repo = SeaOrmBoardRepository::new(testing::sqlite().await);
        let svc = BoardService::new(repo.clone(), EnvelopeFactory, Members);
        let post = svc.create_post("author", "t", "c").await.unwrap();
        svc.add_comment(&post.id, "reader", "hi").await.unwrap();

        let rec = Recorder::default();
        assert_eq!(relay_once(&repo, &rec).await.unwrap(), 1);
        assert_eq!(relay_once(&repo, &rec).await.unwrap(), 0);
        let sent = rec.0.lock().unwrap();
        assert_eq!(sent[0].event_type, types::COMMENT_CREATED);
        assert_eq!(sent[0].payload["postAuthorId"], "author");
    }
}
