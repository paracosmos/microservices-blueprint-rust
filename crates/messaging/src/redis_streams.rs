//! Redis Streams adapter.
//!
//! - publish: `XADD <stream> MAXLEN ~ <n> * event <json>`
//! - consume: consumer group with `XREADGROUP`, `XACK` after success
//! - recovery: `XAUTOCLAIM` takes over messages left pending by a crashed or
//!   stopped consumer; after `max_deliveries` attempts a message goes to
//!   `<stream>.dlq`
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

#[derive(Debug, Clone, Deserialize)]
pub struct RedisConfig {
    /// `redis://user:password@host:port` or `rediss://` for TLS. Secret.
    pub url: Secret<String>,
    /// Approximate number of entries kept per stream.
    #[serde(default = "default_max_len")]
    pub stream_max_len: usize,
}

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
    let mut claim_tick = tokio::time::interval(opts.claim_idle);

    loop {
        tokio::select! {
            () = &mut stop => break,
            _ = claim_tick.tick() => {
                if let Err(e) = reclaim(&mut conn, &opts, &handler).await {
                    tracing::warn!(error = %e, "reclaiming pending events failed");
                }
            }
            res = read_new(&mut conn, &opts) => match res {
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
) -> Result<StreamReadReply, RedisError> {
    let read = StreamReadOptions::default()
        .group(&opts.group, &opts.consumer)
        .count(opts.batch)
        .block(opts.block.as_millis() as usize);
    conn.xread_options(&[&opts.stream], &[">"], &read).await
}

async fn reclaim<H: EventHandler>(
    conn: &mut ConnectionManager,
    opts: &ConsumerOptions,
    handler: &H,
) -> Result<(), RedisError> {
    let claim = StreamAutoClaimOptions::default().count(opts.batch);
    let reply: StreamAutoClaimReply = conn
        .xautoclaim_options(
            &opts.stream,
            &opts.group,
            &opts.consumer,
            opts.claim_idle.as_millis() as usize,
            "0-0",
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
    Ok(())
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
                .xadd(&dlq, "*", &[(FIELD, body), ("error", err.to_string())])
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
