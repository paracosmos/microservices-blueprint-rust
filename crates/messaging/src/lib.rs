//! Asynchronous events between services.
//!
//! Ports: [`EventPublisher`] and [`EventHandler`]. Adapters, chosen by
//! `events.provider` ([`Provider`]): AMQP ([`amqp`]) for RabbitMQ and
//! CloudAMQP, the default, and Redis Streams ([`redis_streams`]) for Redis
//! Cloud, Amazon ElastiCache (Redis OSS or Valkey) and a local Redis.
//! Another broker (SQS, Kafka, NATS) is a new adapter behind the same ports.
//!
//! Delivery is at least once: handlers must be idempotent. The envelope id
//! is the idempotency key.

pub mod amqp;
pub mod redis_streams;

use std::future::Future;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;

/// Wire format shared by every event, the same JSON shape as the original
/// project's `EventEnvelope`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EventEnvelope {
    pub event_id: String,
    pub event_type: String,
    pub version: u32,
    #[serde(with = "time::serde::rfc3339")]
    pub occurred_at: OffsetDateTime,
    pub source: String,
    /// Keep personal data out: send ids and let the consumer look up the rest.
    pub payload: Value,
}

impl EventEnvelope {
    pub fn new(event_type: &str, source: &str, payload: Value) -> Self {
        Self {
            event_id: uuid::Uuid::now_v7().to_string(),
            event_type: event_type.to_string(),
            version: 1,
            occurred_at: OffsetDateTime::now_utc(),
            source: source.to_string(),
            payload,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PublishError {
    #[error("serializing event: {0}")]
    Encode(#[from] serde_json::Error),
    #[error("broker: {0}")]
    Broker(String),
}

/// Sends events to a stream (topic).
pub trait EventPublisher: Send + Sync + 'static {
    fn publish(
        &self,
        stream: &str,
        event: &EventEnvelope,
    ) -> impl Future<Output = Result<(), PublishError>> + Send;
}

/// What a handler wants done with an event it could not process.
#[derive(Debug, thiserror::Error)]
pub enum HandleError {
    /// Try again later (database down, timeout).
    #[error("retryable: {0}")]
    Retry(String),
    /// Will never succeed (malformed payload): move to the dead-letter stream.
    #[error("rejected: {0}")]
    Reject(String),
}

/// Processes events of one consumer group.
pub trait EventHandler: Send + Sync + 'static {
    fn handle(&self, event: &EventEnvelope)
    -> impl Future<Output = Result<(), HandleError>> + Send;
}

/// The broker behind the ports (`events.provider`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    /// AMQP 0-9-1: RabbitMQ, or LavinMQ on CloudAMQP.
    #[default]
    Rabbitmq,
    Redis,
}

/// The publisher of the configured [`Provider`].
#[derive(Clone)]
pub enum Publisher {
    Amqp(amqp::AmqpPublisher),
    Redis(redis_streams::RedisPublisher),
}

impl EventPublisher for Publisher {
    async fn publish(&self, stream: &str, event: &EventEnvelope) -> Result<(), PublishError> {
        match self {
            Self::Amqp(p) => p.publish(stream, event).await,
            Self::Redis(p) => p.publish(stream, event).await,
        }
    }
}

/// Stream names, shared by publishers and consumers.
pub mod streams {
    pub const BOARD_EVENTS: &str = "board.events";
}

/// Event types.
pub mod types {
    pub const COMMENT_CREATED: &str = "board.comment.created";
}
