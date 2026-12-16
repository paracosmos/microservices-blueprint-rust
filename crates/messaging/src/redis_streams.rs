//! Redis Streams adapter.
//!
//! - publish: `XADD <stream> MAXLEN ~ <n> * event <json>`
//! - consume: consumer group with `XREADGROUP`, `XACK` after success
//! - recovery: `XAUTOCLAIM` takes over messages left pending by a crashed or
//!   stopped consumer, one batch per loop turn until the whole backlog was
//!   seen; after `max_deliveries` attempts a message goes to
//!   `<stream>.dlq` (`event` and `error`, capped near 10,000 entries)
//!
//! COMPROMISE (cost): Redis Cloud's free plan has no TLS, so events cross the
//! internet in clear text. Events carry ids only. `rediss://` URLs (TLS) work
//! as is for paid plans and ElastiCache.

use std::time::Duration;

use blueprint_core::secret::Secret;
use blueprint_core::shutdown::Shutdown;
use redis::aio::ConnectionManager;
use redis::streams::{
    StreamAutoClaimOptions, StreamAutoClaimReply, StreamReadOptions, StreamReadReply,
};
use redis::{AsyncCommands, RedisError, Value};
use serde::Deserialize;

use crate::{EventEnvelope, EventHandler, EventPublisher, HandleError, PublishError};

const FIELD: &str = "event";

/// Where a pass over the pending entries starts, and what `XAUTOCLAIM`
/// answers once it reached their end.
const PENDING_START: &str = "0-0";

#[derive(Debug, Clone, Deserialize)]
pub struct RedisConfig {
    /// `redis://user:password@host:port` or `rediss://` for TLS. Secret.
    pub url: Secret<String>,
    /// Approximate number of entries kept per stream.
    #[serde(default = "default_max_len")]
    pub stream_max_len: usize,
}

/// Approximate cap on a dead-letter stream; the oldest entries go first.
const DEAD_LETTER_MAX_LEN: usize = 10_000;

fn default_max_len() -> usize {
    10_000
}

pub async fn connect(cfg: &RedisConfig) -> Result<ConnectionManager, RedisError> {
    let client = redis::Client::open(cfg.url.expose().as_str())?;
    ConnectionManager::new(client).await
}

/// Opens a connection for [`consume`].
///
/// `XREADGROUP BLOCK` holds the request open for `opts.block`, which is longer
/// than the client's default response timeout, so a consumer needs its own
/// connection with a timeout above the block time. Sharing it with publishers
/// would also make them wait behind the blocking read.
pub async fn connect_consumer(
    cfg: &RedisConfig,
    opts: &ConsumerOptions,
) -> Result<ConnectionManager, RedisError> {
    let client = redis::Client::open(cfg.url.expose().as_str())?;
    let config = redis::aio::ConnectionManagerConfig::new()
        .set_response_timeout(Some(opts.block + Duration::from_secs(5)));
    ConnectionManager::new_with_config(client, config).await
}

#[derive(Clone)]
pub struct RedisPublisher {
    conn: ConnectionManager,
    max_len: usize,
}

impl RedisPublisher {
    pub fn new(conn: ConnectionManager, cfg: &RedisConfig) -> Self {
        Self {
            conn,
            max_len: cfg.stream_max_len,
        }
    }
}

impl EventPublisher for RedisPublisher {
    async fn publish(&self, stream: &str, event: &EventEnvelope) -> Result<(), PublishError> {
        let json = serde_json::to_string(event)?;
        let mut conn = self.conn.clone();
        let _: String = conn
            .xadd_maxlen(
                stream,
                redis::streams::StreamMaxlen::Approx(self.max_len),
                "*",
                &[(FIELD, json)],
            )
            .await
            .map_err(|e| PublishError::Broker(e.to_string()))?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ConsumerOptions {
    pub stream: String,
    pub group: String,
    /// Unique per process, for example the machine or pod name.
    pub consumer: String,
    pub batch: usize,
    pub block: Duration,
    /// Pending messages idle this long are claimed again.
    pub claim_idle: Duration,
    pub max_deliveries: usize,
}

impl ConsumerOptions {
    pub fn new(stream: &str, group: &str, consumer: String) -> Self {
        Self {
            stream: stream.to_string(),
            group: group.to_string(),
            consumer,
            batch: 16,
            block: Duration::from_secs(5),
            claim_idle: Duration::from_secs(60),
            max_deliveries: 5,
        }
    }
}

/// Runs a consumer group loop until shutdown.
pub async fn consume<H: EventHandler>(
    mut conn: ConnectionManager,
    opts: ConsumerOptions,
    handler: H,
    shutdown: Shutdown,
) -> Result<(), RedisError> {
    ensure_group(&mut conn, &opts).await?;
    tracing::info!(stream = %opts.stream, group = %opts.group, consumer = %opts.consumer, "event consumer started");

    let stop = shutdown.wait();
    tokio::pin!(stop);
    let mut next_claim = tokio::time::Instant::now();
    let mut claim_from = PENDING_START.to_string();

    loop {
        // Reclaim between reads, never racing a read: a cancelled XREADGROUP
        // still delivers on the server, which would leave that entry pending
        // and unprocessed until the next reclaim.
        if tokio::time::Instant::now() >= next_claim {
            claim_from = resume_from(reclaim(&mut conn, &opts, &handler, &claim_from).await);
            if claim_from == PENDING_START {
                next_claim = tokio::time::Instant::now() + opts.claim_idle;
            }
        }
        // In the middle of a pass, take what is there and go on claiming.
        let wait = claim_from == PENDING_START;
        tokio::select! {
            // Stopping mid-read is safe: anything delivered is reclaimed later.
            () = &mut stop => break,
            res = read_new(&mut conn, &opts, wait) => match res {
                Ok(reply) => {
                    for key in reply.keys {
                        for entry in key.ids {
                            process(&mut conn, &opts, &handler, &entry.id, entry.map.get(FIELD), 1).await;
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "reading events failed, retrying");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            },
        }
    }
    tracing::info!("event consumer stopped");
    Ok(())
}

async fn ensure_group(
    conn: &mut ConnectionManager,
    opts: &ConsumerOptions,
) -> Result<(), RedisError> {
    let res: Result<(), RedisError> = conn
        .xgroup_create_mkstream(&opts.stream, &opts.group, "0")
        .await;
    match res {
        Ok(()) => Ok(()),
        Err(e) if e.code() == Some("BUSYGROUP") => Ok(()),
        Err(e) => Err(e),
    }
}

async fn read_new(
    conn: &mut ConnectionManager,
    opts: &ConsumerOptions,
    wait: bool,
) -> Result<StreamReadReply, RedisError> {
    let mut read = StreamReadOptions::default()
        .group(&opts.group, &opts.consumer)
        .count(opts.batch);
    if wait {
        read = read.block(opts.block.as_millis() as usize);
    }
    conn.xread_options(&[&opts.stream], &[">"], &read).await
}

/// Claims and handles one batch of idle entries from `from` on. Returns where
/// the next batch starts, [`PENDING_START`] at the end of the pass.
async fn reclaim<H: EventHandler>(
    conn: &mut ConnectionManager,
    opts: &ConsumerOptions,
    handler: &H,
    from: &str,
) -> Result<String, RedisError> {
    let claim = StreamAutoClaimOptions::default().count(opts.batch);
    let reply: StreamAutoClaimReply = conn
        .xautoclaim_options(
            &opts.stream,
            &opts.group,
            &opts.consumer,
            opts.claim_idle.as_millis() as usize,
            from,
            claim,
        )
        .await?;
    for entry in reply.claimed {
        let deliveries = delivery_count(conn, opts, &entry.id).await.unwrap_or(1);
        process(
            conn,
            opts,
            handler,
            &entry.id,
            entry.map.get(FIELD),
            deliveries,
        )
        .await;
    }
    Ok(reply.next_stream_id)
}

/// Where the next batch starts. An error ends the pass, so the next claim
/// waits `claim_idle` instead of failing again at once.
fn resume_from(claimed: Result<String, RedisError>) -> String {
    claimed.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "reclaiming pending events failed");
        PENDING_START.to_string()
    })
}

async fn delivery_count(
    conn: &mut ConnectionManager,
    opts: &ConsumerOptions,
    id: &str,
) -> Result<usize, RedisError> {
    let reply: redis::streams::StreamPendingCountReply = conn
        .xpending_count(&opts.stream, &opts.group, id, id, 1)
        .await?;
    Ok(reply.ids.first().map_or(1, |p| p.times_delivered))
}

async fn process<H: EventHandler>(
    conn: &mut ConnectionManager,
    opts: &ConsumerOptions,
    handler: &H,
    id: &str,
    raw: Option<&Value>,
    deliveries: usize,
) {
    let event = raw
        .and_then(|v| redis::from_redis_value::<String>(v.clone()).ok())
        .ok_or_else(|| HandleError::Reject("missing event field".into()))
        .and_then(|s| {
            serde_json::from_str::<EventEnvelope>(&s)
                .map_err(|e| HandleError::Reject(e.to_string()))
        });

    let outcome = match &event {
        Ok(ev) => handler.handle(ev).await,
        Err(_) => Err(HandleError::Reject("undecodable".into())),
    };

    match outcome {
        Ok(()) => ack(conn, opts, id).await,
        Err(HandleError::Retry(reason)) if deliveries < opts.max_deliveries => {
            // Left pending; XAUTOCLAIM brings it back after claim_idle.
            tracing::warn!(%id, deliveries, %reason, "event will be retried");
        }
        Err(err) => {
            tracing::error!(%id, deliveries, error = %err, "event moved to dead-letter stream");
            let dlq = format!("{}.dlq", opts.stream);
            let body = raw
                .and_then(|v| redis::from_redis_value::<String>(v.clone()).ok())
                .unwrap_or_default();
            let res: Result<String, RedisError> = conn
                .xadd_maxlen(
                    &dlq,
                    redis::streams::StreamMaxlen::Approx(DEAD_LETTER_MAX_LEN),
                    "*",
                    &[(FIELD, body), ("error", err.to_string())],
                )
                .await;
            if let Err(e) = res {
                tracing::error!(error = %e, "writing to dead-letter stream failed");
                return;
            }
            ack(conn, opts, id).await;
        }
    }
}

async fn ack(conn: &mut ConnectionManager, opts: &ConsumerOptions, id: &str) {
    let res: Result<usize, RedisError> = conn.xack(&opts.stream, &opts.group, &[id]).await;
    if let Err(e) = res {
        tracing::warn!(%id, error = %e, "XACK failed, event may be delivered again");
    }
}

/// Integration tests against a real Redis. They run only when
/// `TEST_REDIS_URL` is set (CI starts a Redis service; locally use
/// `docker compose -f deploy/compose/dev.yml up -d redis`).
#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use redis::streams::{StreamClaimOptions, StreamClaimReply};
    use serde_json::json;

    use super::*;

    fn redis_url() -> Option<String> {
        std::env::var("TEST_REDIS_URL").ok()
    }

    fn config(url: String) -> RedisConfig {
        RedisConfig {
            url: Secret::new(url),
            stream_max_len: 100,
        }
    }

    /// Records every event and answers with a fixed outcome.
    #[derive(Clone)]
    struct Recorder {
        seen: Arc<Mutex<Vec<EventEnvelope>>>,
        outcome: fn() -> Result<(), HandleError>,
    }

    impl Recorder {
        fn new(outcome: fn() -> Result<(), HandleError>) -> Self {
            Self {
                seen: Arc::default(),
                outcome,
            }
        }

        fn count(&self) -> usize {
            self.seen.lock().unwrap().len()
        }
    }

    impl EventHandler for Recorder {
        async fn handle(&self, event: &EventEnvelope) -> Result<(), HandleError> {
            self.seen.lock().unwrap().push(event.clone());
            (self.outcome)()
        }
    }

    fn options(stream: &str) -> ConsumerOptions {
        ConsumerOptions {
            block: Duration::from_millis(100),
            claim_idle: Duration::from_millis(100),
            max_deliveries: 2,
            ..ConsumerOptions::new(stream, "test-group", "test-consumer".into())
        }
    }

    /// Runs the consumer until `done` holds or the deadline passes.
    async fn run_until(
        cfg: &RedisConfig,
        opts: ConsumerOptions,
        handler: Recorder,
        done: impl Fn(&Recorder) -> bool,
    ) {
        let conn = connect_consumer(cfg, &opts).await.unwrap();
        let (tx, shutdown) = Shutdown::manual();
        let probe = handler.clone();
        let task = tokio::spawn(consume(conn, opts, handler, shutdown));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !done(&probe) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tx.send(true).unwrap();
        task.await.unwrap().unwrap();
    }

    async fn pending(cfg: &RedisConfig, stream: &str) -> usize {
        let mut conn = connect(cfg).await.unwrap();
        let reply: redis::streams::StreamPendingReply =
            conn.xpending(stream, "test-group").await.unwrap();
        reply.count()
    }

    async fn stream_len(cfg: &RedisConfig, stream: &str) -> usize {
        let mut conn = connect(cfg).await.unwrap();
        conn.xlen(stream).await.unwrap()
    }

    #[tokio::test]
    async fn published_event_is_handled_and_acked() {
        let Some(url) = redis_url() else { return };
        let cfg = config(url);
        let stream = format!("test.{}", uuid::Uuid::now_v7());
        let event = EventEnvelope::new("test.happened", "test", json!({"id": "1"}));

        let publisher = RedisPublisher::new(connect(&cfg).await.unwrap(), &cfg);
        // The group starts at "0", so an event published first is still read.
        publisher.publish(&stream, &event).await.unwrap();

        let handler = Recorder::new(|| Ok(()));
        run_until(&cfg, options(&stream), handler.clone(), |h| h.count() == 1).await;

        assert_eq!(handler.seen.lock().unwrap()[0], event);
        assert_eq!(pending(&cfg, &stream).await, 0);
    }

    #[tokio::test]
    async fn rejected_event_goes_to_the_dead_letter_stream() {
        let Some(url) = redis_url() else { return };
        let cfg = config(url);
        let stream = format!("test.{}", uuid::Uuid::now_v7());
        let publisher = RedisPublisher::new(connect(&cfg).await.unwrap(), &cfg);
        publisher
            .publish(&stream, &EventEnvelope::new("t", "test", json!({})))
            .await
            .unwrap();

        let handler = Recorder::new(|| Err(HandleError::Reject("bad".into())));
        run_until(&cfg, options(&stream), handler.clone(), |h| h.count() == 1).await;

        assert_eq!(stream_len(&cfg, &format!("{stream}.dlq")).await, 1);
        assert_eq!(pending(&cfg, &stream).await, 0);
    }

    #[tokio::test]
    async fn retried_event_is_reclaimed_then_dead_lettered() {
        let Some(url) = redis_url() else { return };
        let cfg = config(url);
        let stream = format!("test.{}", uuid::Uuid::now_v7());
        let publisher = RedisPublisher::new(connect(&cfg).await.unwrap(), &cfg);
        publisher
            .publish(&stream, &EventEnvelope::new("t", "test", json!({})))
            .await
            .unwrap();

        let handler = Recorder::new(|| Err(HandleError::Retry("db down".into())));
        let dlq = format!("{stream}.dlq");
        run_until(&cfg, options(&stream), handler.clone(), |h| h.count() >= 2).await;

        // First delivery is left pending, XAUTOCLAIM delivers it again, and
        // at max_deliveries (2) it moves to the dead-letter stream.
        assert_eq!(handler.count(), 2);
        assert_eq!(stream_len(&cfg, &dlq).await, 1);
        assert_eq!(pending(&cfg, &stream).await, 0);
    }

    /// Publishes `count` events and leaves them pending with a consumer that
    /// is gone; the last `old` of them count as idle for two minutes.
    async fn leave_pending(cfg: &RedisConfig, stream: &str, count: usize, old: usize) {
        let publisher = RedisPublisher::new(connect(cfg).await.unwrap(), cfg);
        for n in 0..count {
            let event = EventEnvelope::new("t", "test", json!({"n": n}));
            publisher.publish(stream, &event).await.unwrap();
        }
        let mut conn = connect(cfg).await.unwrap();
        let _: () = conn.xgroup_create(stream, "test-group", "0").await.unwrap();
        let read = StreamReadOptions::default().group("test-group", "gone");
        let reply: StreamReadReply = conn.xread_options(&[stream], &[">"], &read).await.unwrap();
        let ids: Vec<String> = reply.keys[0].ids.iter().map(|e| e.id.clone()).collect();
        let idle = StreamClaimOptions::default().idle(120_000);
        let _: StreamClaimReply = conn
            .xclaim_options(stream, "test-group", "gone", 0, &ids[count - old..], idle)
            .await
            .unwrap();
    }

    /// The `n` of every event the handler saw, in order.
    fn seen(handler: &Recorder) -> Vec<u64> {
        let seen = handler.seen.lock().unwrap();
        seen.iter()
            .map(|e| e.payload["n"].as_u64().unwrap())
            .collect()
    }

    fn slow_claims(stream: &str, batch: usize) -> ConsumerOptions {
        ConsumerOptions {
            batch,
            claim_idle: Duration::from_secs(60),
            max_deliveries: 5,
            ..options(stream)
        }
    }

    #[test]
    fn a_failed_claim_ends_the_pass() {
        let failed = RedisError::from((redis::ErrorKind::Io, "down"));
        assert_eq!(resume_from(Err(failed)), PENDING_START);
        assert_eq!(resume_from(Ok("7-1".into())), "7-1");
    }

    /// A read that waited would outlast the test.
    #[tokio::test]
    async fn a_backlog_is_claimed_in_one_pass_without_waiting() {
        let Some(url) = redis_url() else { return };
        let cfg = config(url);
        let stream = format!("test.{}", uuid::Uuid::now_v7());
        leave_pending(&cfg, &stream, 40, 40).await;

        let handler = Recorder::new(|| Ok(()));
        let opts = ConsumerOptions {
            block: Duration::from_secs(30),
            ..slow_claims(&stream, 16)
        };
        run_until(&cfg, opts, handler.clone(), |h| h.count() >= 40).await;

        assert_eq!(seen(&handler), (0..40).collect::<Vec<_>>());
        assert_eq!(pending(&cfg, &stream).await, 0);
    }

    #[tokio::test]
    async fn a_new_event_does_not_wait_for_the_backlog() {
        let Some(url) = redis_url() else { return };
        let cfg = config(url);
        let stream = format!("test.{}", uuid::Uuid::now_v7());
        leave_pending(&cfg, &stream, 40, 40).await;
        let publisher = RedisPublisher::new(connect(&cfg).await.unwrap(), &cfg);
        let event = EventEnvelope::new("t", "test", json!({"n": 40}));
        publisher.publish(&stream, &event).await.unwrap();

        let handler = Recorder::new(|| Ok(()));
        let opts = slow_claims(&stream, 16);
        run_until(&cfg, opts, handler.clone(), |h| h.count() >= 41).await;

        // Handled after the first claimed batch.
        assert_eq!(seen(&handler)[16], 40);
        assert_eq!(pending(&cfg, &stream).await, 0);
    }

    #[tokio::test]
    async fn one_pass_retries_each_failing_event_once() {
        let Some(url) = redis_url() else { return };
        let cfg = config(url);
        let stream = format!("test.{}", uuid::Uuid::now_v7());
        leave_pending(&cfg, &stream, 40, 40).await;

        let handler = Recorder::new(|| Err(HandleError::Retry("db down".into())));
        let opts = slow_claims(&stream, 16);
        run_until(&cfg, opts, handler.clone(), |h| h.count() >= 40).await;

        assert_eq!(seen(&handler), (0..40).collect::<Vec<_>>());
        assert_eq!(pending(&cfg, &stream).await, 40);
    }

    /// `XAUTOCLAIM` examines ten entries per requested one, so an empty batch
    /// does not mean that nothing further back can be claimed.
    #[tokio::test]
    async fn a_pass_goes_on_behind_entries_that_are_not_idle_yet() {
        let Some(url) = redis_url() else { return };
        let cfg = config(url);
        let stream = format!("test.{}", uuid::Uuid::now_v7());
        leave_pending(&cfg, &stream, 26, 1).await;

        let handler = Recorder::new(|| Ok(()));
        let opts = slow_claims(&stream, 2);
        run_until(&cfg, opts, handler.clone(), |h| h.count() >= 1).await;

        assert_eq!(seen(&handler), [25]);
        assert_eq!(pending(&cfg, &stream).await, 25);
    }

    #[tokio::test]
    async fn undecodable_entry_is_rejected() {
        let Some(url) = redis_url() else { return };
        let cfg = config(url);
        let stream = format!("test.{}", uuid::Uuid::now_v7());
        let mut conn = connect(&cfg).await.unwrap();
        let _: String = conn
            .xadd(&stream, "*", &[(FIELD, "not json")])
            .await
            .unwrap();

        let handler = Recorder::new(|| Ok(()));
        let dlq = format!("{stream}.dlq");
        let opts = options(&stream);
        let consumer = connect_consumer(&cfg, &opts).await.unwrap();
        let (tx, shutdown) = Shutdown::manual();
        let task = tokio::spawn(consume(consumer, opts, handler.clone(), shutdown));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while stream_len(&cfg, &dlq).await == 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tx.send(true).unwrap();
        task.await.unwrap().unwrap();

        assert_eq!(handler.count(), 0, "the handler never sees a broken entry");
        assert_eq!(stream_len(&cfg, &dlq).await, 1);
    }
}
