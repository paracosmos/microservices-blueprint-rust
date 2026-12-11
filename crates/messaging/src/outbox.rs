//! Transactional outbox relay: publishes the rows a service wrote in the
//! transaction of each change, in order and at least once (several
//! instances may publish the same row), so consumers must be idempotent.

use std::future::Future;
use std::time::Duration;

use blueprint_core::shutdown::Shutdown;

use crate::{EventEnvelope, EventPublisher};

/// A row waiting to be published: its id and the envelope JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingEvent {
    pub id: String,
    pub body: String,
}

/// The outbox table, as the relay reads it. Errors are the database's message.
pub trait OutboxStore: Send + Sync + 'static {
    /// Oldest first.
    fn pending(&self, limit: u64)
    -> impl Future<Output = Result<Vec<PendingEvent>, String>> + Send;
    fn mark_published(&self, ids: &[String]) -> impl Future<Output = Result<(), String>> + Send;
    /// Deletes rows published longer ago than `older_than`. Returns the count.
    fn purge_published(
        &self,
        older_than: Duration,
    ) -> impl Future<Output = Result<u64, String>> + Send;
}

/// When the relay runs and how long published rows are kept.
#[derive(Debug, Clone, Copy)]
pub struct RelaySchedule {
    pub every: Duration,
    pub keep: Duration,
}

impl RelaySchedule {
    /// From the `events.relay_interval_ms` and `events.outbox_retention_days` settings.
    pub fn from_settings(interval_ms: u64, retention_days: u64) -> Self {
        Self {
            every: Duration::from_millis(interval_ms),
            keep: Duration::from_secs(retention_days * 86_400),
        }
    }
}

/// Publishes pending rows to `stream` every `schedule.every` until shutdown.
///
/// Once an hour it also deletes rows published more than `schedule.keep`
/// ago, so the table holds only recent history.
pub async fn run_relay<S: OutboxStore, P: EventPublisher>(
    store: S,
    publisher: P,
    stream: &'static str,
    schedule: RelaySchedule,
    shutdown: Shutdown,
) {
    let stop = shutdown.wait();
    tokio::pin!(stop);
    let mut tick = tokio::time::interval(schedule.every);
    let mut purge = tokio::time::interval(Duration::from_secs(3600));
    loop {
        tokio::select! {
            () = &mut stop => break,
            _ = tick.tick() => {
                if let Err(e) = relay_once(&store, &publisher, stream).await {
                    tracing::warn!(error = %e, "outbox relay failed, will retry");
                }
            }
            _ = purge.tick() => match store.purge_published(schedule.keep).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(count = n, "purged published outbox rows"),
                Err(e) => tracing::warn!(error = %e, "purging the outbox failed"),
            },
        }
    }
    // Last pass so events written just before shutdown are not delayed.
    let _ = relay_once(&store, &publisher, stream).await;
}

/// Publishes up to 100 pending rows in order, stopping at the first failure.
/// Returns how many were published.
pub async fn relay_once<S: OutboxStore, P: EventPublisher>(
    store: &S,
    publisher: &P,
    stream: &str,
) -> Result<usize, String> {
    let events = store.pending(100).await?;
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
        if let Err(err) = publisher.publish(stream, &envelope).await {
            // Keep order: stop at the first failure.
            store.mark_published(&done).await?;
            return Err(err.to_string());
        }
        done.push(e.id.clone());
    }
    store.mark_published(&done).await?;
    Ok(done.len())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::*;
    use crate::PublishError;

    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<EventEnvelope>>>);

    impl EventPublisher for Recorder {
        async fn publish(&self, _stream: &str, event: &EventEnvelope) -> Result<(), PublishError> {
            self.0.lock().unwrap().push(event.clone());
            Ok(())
        }
    }

    /// Fails from the second publish on.
    #[derive(Clone, Default)]
    struct FailSecond(Arc<Mutex<usize>>);

    impl EventPublisher for FailSecond {
        async fn publish(&self, _stream: &str, _event: &EventEnvelope) -> Result<(), PublishError> {
            let mut n = self.0.lock().unwrap();
            *n += 1;
            if *n > 1 {
                return Err(PublishError::Broker("down".into()));
            }
            Ok(())
        }
    }

    #[derive(Default)]
    struct Table {
        rows: Mutex<Vec<(PendingEvent, bool)>>,
    }

    impl Table {
        fn with(bodies: &[&str]) -> Self {
            let rows = bodies
                .iter()
                .enumerate()
                .map(|(i, b)| {
                    let e = PendingEvent {
                        id: format!("e{i}"),
                        body: (*b).to_string(),
                    };
                    (e, false)
                })
                .collect();
            Self {
                rows: Mutex::new(rows),
            }
        }
    }

    impl OutboxStore for Table {
        async fn pending(&self, limit: u64) -> Result<Vec<PendingEvent>, String> {
            let rows = self.rows.lock().unwrap();
            Ok(rows
                .iter()
                .filter(|(_, sent)| !sent)
                .take(usize::try_from(limit).unwrap_or(usize::MAX))
                .map(|(e, _)| e.clone())
                .collect())
        }
        async fn mark_published(&self, ids: &[String]) -> Result<(), String> {
            let mut rows = self.rows.lock().unwrap();
            rows.iter_mut()
                .filter(|(e, _)| ids.contains(&e.id))
                .for_each(|(_, sent)| *sent = true);
            Ok(())
        }
        async fn purge_published(&self, _older_than: Duration) -> Result<u64, String> {
            Ok(0)
        }
    }

    fn envelope() -> String {
        serde_json::to_string(&EventEnvelope::new("t", "test", json!({}))).unwrap()
    }

    #[tokio::test]
    async fn relay_publishes_each_row_once_and_skips_a_broken_one() {
        // given
        let table = Table::with(&[&envelope(), "not json", &envelope()]);
        let rec = Recorder::default();
        // when
        let first = relay_once(&table, &rec, "s").await.unwrap();
        let second = relay_once(&table, &rec, "s").await.unwrap();
        // then
        assert_eq!(
            first, 3,
            "the broken row is marked so it does not block the rest"
        );
        assert_eq!(second, 0);
        assert_eq!(rec.0.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn relay_stops_at_the_first_failure_and_keeps_the_rest() {
        // given
        let table = Table::with(&[&envelope(), &envelope(), &envelope()]);
        // when
        let res = relay_once(&table, &FailSecond::default(), "s").await;
        // then
        assert!(res.is_err());
        assert_eq!(table.pending(10).await.unwrap().len(), 2);
    }
}
