//! AMQP 0-9-1 adapter: RabbitMQ, LavinMQ and CloudAMQP.
//!
//! Topology for a stream `<s>` and consumer group `<g>`. The Kotlin
//! repository declares the same names and arguments: a broker refuses a
//! second declaration with different arguments.
//!
//! - `<s>`: durable topic exchange. An event is published with its type as
//!   the routing key, persistent, with publisher confirms and `mandatory`, so
//!   an event that no queue takes is a failure and stays in the outbox.
//! - `<s>.<g>`: the group's durable queue, bound with `#`. Every instance of
//!   the group consumes from it, so each event reaches one instance.
//! - `<s>.<g>.retry`: holds an event the handler asked to retry for
//!   `retry_delay`, then dead-letters it back to `<s>.<g>`. The
//!   `x-retry-count` header counts the retries.
//! - `<s>.dlx` (fanout) and `<s>.dlq`: rejected events, and those still
//!   failing after `max_deliveries`, are dead-lettered here.
//!
//! Queues are quorum queues on RabbitMQ (`queue_type: quorum`). LavinMQ,
//! the broker of CloudAMQP's free plan, has no quorum queues: use
//! `queue_type: classic` there.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use blueprint_core::secret::Secret;
use blueprint_core::shutdown::Shutdown;
use futures_util::StreamExt;
use lapin::message::Delivery;
use lapin::options::{
    BasicAckOptions, BasicConsumeOptions, BasicPublishOptions, BasicQosOptions, BasicRejectOptions,
    ConfirmSelectOptions, ExchangeDeclareOptions, QueueBindOptions, QueueDeclareOptions,
};
use lapin::types::{AMQPValue, FieldTable, ShortString};
use lapin::{
    BasicProperties, Channel, Confirmation, Connection, ConnectionProperties, ExchangeKind,
};
use serde::Deserialize;
use tokio::sync::Mutex;

use crate::{EventEnvelope, EventHandler, EventPublisher, HandleError, PublishError};

/// Header that counts how many times an event went through the retry queue.
pub const RETRY_COUNT_HEADER: &str = "x-retry-count";

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AmqpConfig {
    /// `amqp://user:password@host:port/vhost`, or `amqps://` for TLS. Secret.
    /// Empty when the provider is not `rabbitmq`.
    pub url: Secret<String>,
    pub queue_type: QueueType,
    /// Unacknowledged events a consumer holds at once.
    pub prefetch: u16,
}

impl Default for AmqpConfig {
    fn default() -> Self {
        Self {
            url: Secret::new(String::new()),
            queue_type: QueueType::default(),
            prefetch: 16,
        }
    }
}

impl AmqpConfig {
    /// Whether a broker URL is set.
    pub fn is_set(&self) -> bool {
        !self.url.expose().is_empty()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueueType {
    /// Replicated queues (RabbitMQ 3.8+), the RabbitMQ default for durable data.
    #[default]
    Quorum,
    /// The broker's plain durable queue, for brokers without quorum queues.
    Classic,
}

impl QueueType {
    fn arguments(self) -> FieldTable {
        let mut args = FieldTable::default();
        if self == Self::Quorum {
            args.insert("x-queue-type".into(), long_string("quorum"));
        }
        args
    }
}

fn long_string(value: &str) -> AMQPValue {
    AMQPValue::LongString(value.into())
}

/// Bounds one publish (connecting included), so a half-open connection does
/// not hold the relay. A timed-out event stays in the outbox and may be
/// delivered twice; consumers deduplicate.
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(10);

/// Headers the broker adds on each dead-letter hop; the retry copy leaves
/// them out so they do not grow with every retry.
const BROKER_DEATH_HEADERS: [&str; 3] = ["x-death", "x-first-death-", "x-last-death-"];

async fn connect(cfg: &AmqpConfig, name: &str) -> lapin::Result<Connection> {
    let props = ConnectionProperties::default().with_connection_name(name.into());
    Connection::connect(cfg.url.expose(), props).await
}

/// Publishes with confirms over one lazily opened connection. A broken
/// connection is dropped and opened again on the next publish; the outbox
/// keeps the events meanwhile.
#[derive(Clone)]
pub struct AmqpPublisher {
    cfg: AmqpConfig,
    name: String,
    link: Arc<Mutex<Option<Link>>>,
}

struct Link {
    // Kept so the connection lives as long as the channel.
    _connection: Connection,
    channel: Channel,
    exchanges: HashSet<String>,
}

impl AmqpPublisher {
    /// `name` labels the connection in the broker's management UI.
    pub fn new(cfg: &AmqpConfig, name: &str) -> Self {
        Self {
            cfg: cfg.clone(),
            name: name.to_string(),
            link: Arc::default(),
        }
    }

    async fn open(&self) -> lapin::Result<Link> {
        let connection = connect(&self.cfg, &self.name).await?;
        let channel = connection.create_channel().await?;
        channel
            .confirm_select(ConfirmSelectOptions::default())
            .await?;
        Ok(Link {
            _connection: connection,
            channel,
            exchanges: HashSet::new(),
        })
    }
}

impl EventPublisher for AmqpPublisher {
    async fn publish(&self, stream: &str, event: &EventEnvelope) -> Result<(), PublishError> {
        let body = serde_json::to_vec(event)?;
        let mut guard = self.link.lock().await;
        let sent = tokio::time::timeout(PUBLISH_TIMEOUT, async {
            if guard.is_none() {
                *guard = Some(self.open().await?);
            }
            let Some(link) = guard.as_mut() else {
                unreachable!("opened above");
            };
            if !link.exchanges.contains(stream) {
                declare_exchange(&link.channel, stream, ExchangeKind::Topic).await?;
                link.exchanges.insert(stream.to_string());
            }
            let properties = BasicProperties::default()
                .with_content_type("application/json".into())
                .with_delivery_mode(2)
                .with_message_id(event.event_id.as_str().into())
                .with_type(event.event_type.as_str().into());
            link.channel
                .basic_publish(
                    stream.into(),
                    event.event_type.as_str().into(),
                    BasicPublishOptions {
                        mandatory: true,
                        ..BasicPublishOptions::default()
                    },
                    &body,
                    properties,
                )
                .await?
                .await
        })
        .await;

        let Ok(sent) = sent else {
            *guard = None;
            return Err(PublishError::Broker(format!(
                "no confirm from the broker within {PUBLISH_TIMEOUT:?}"
            )));
        };
        match sent {
            Ok(Confirmation::Ack(None)) => Ok(()),
            Ok(Confirmation::Ack(Some(returned))) => Err(PublishError::Broker(format!(
                "no queue is bound to {stream} for {}: {}",
                event.event_type, returned.reply_text
            ))),
            Ok(Confirmation::Nack(_)) => Err(PublishError::Broker(format!(
                "the broker did not store the event on {stream}"
            ))),
            Ok(Confirmation::NotRequested) => {
                Err(PublishError::Broker("publisher confirms are off".into()))
            }
            Err(e) => {
                *guard = None;
                Err(PublishError::Broker(e.to_string()))
            }
        }
    }
}

async fn declare_exchange(channel: &Channel, name: &str, kind: ExchangeKind) -> lapin::Result<()> {
    channel
        .exchange_declare(
            name.into(),
            kind,
            ExchangeDeclareOptions {
                durable: true,
                ..ExchangeDeclareOptions::default()
            },
            FieldTable::default(),
        )
        .await
}

async fn declare_queue(channel: &Channel, name: &str, args: FieldTable) -> lapin::Result<()> {
    channel
        .queue_declare(
            name.into(),
            QueueDeclareOptions {
                durable: true,
                ..QueueDeclareOptions::default()
            },
            args,
        )
        .await
        .map(|_| ())
}

#[derive(Debug, Clone)]
pub struct ConsumerOptions {
    pub stream: String,
    pub group: String,
    /// Unique per process, for example the machine or pod name.
    pub consumer: String,
    /// How long an event waits in the retry queue.
    pub retry_delay: Duration,
    pub max_deliveries: u32,
}

impl ConsumerOptions {
    pub fn new(stream: &str, group: &str, consumer: String) -> Self {
        Self {
            stream: stream.to_string(),
            group: group.to_string(),
            consumer,
            retry_delay: Duration::from_secs(60),
            max_deliveries: 5,
        }
    }

    pub fn queue(&self) -> String {
        format!("{}.{}", self.stream, self.group)
    }

    pub fn retry_queue(&self) -> String {
        format!("{}.retry", self.queue())
    }

    pub fn dead_letter_exchange(&self) -> String {
        format!("{}.dlx", self.stream)
    }

    pub fn dead_letter_queue(&self) -> String {
        format!("{}.dlq", self.stream)
    }
}

/// Declares the exchanges and queues of `opts`. Safe to repeat.
pub async fn declare_topology(
    channel: &Channel,
    queue_type: QueueType,
    opts: &ConsumerOptions,
) -> lapin::Result<()> {
    let dlx = opts.dead_letter_exchange();
    let dlq = opts.dead_letter_queue();
    let queue = opts.queue();
    let retry = opts.retry_queue();

    declare_exchange(channel, &opts.stream, ExchangeKind::Topic).await?;
    declare_exchange(channel, &dlx, ExchangeKind::Fanout).await?;

    declare_queue(channel, &dlq, queue_type.arguments()).await?;
    bind(channel, &dlq, &dlx, "").await?;

    let mut args = queue_type.arguments();
    args.insert("x-dead-letter-exchange".into(), long_string(&dlx));
    declare_queue(channel, &queue, args).await?;
    bind(channel, &queue, &opts.stream, "#").await?;

    let mut args = queue_type.arguments();
    let ttl = i32::try_from(opts.retry_delay.as_millis()).unwrap_or(i32::MAX);
    args.insert("x-message-ttl".into(), AMQPValue::LongInt(ttl));
    args.insert("x-dead-letter-exchange".into(), long_string(""));
    args.insert("x-dead-letter-routing-key".into(), long_string(&queue));
    declare_queue(channel, &retry, args).await
}

async fn bind(channel: &Channel, queue: &str, exchange: &str, key: &str) -> lapin::Result<()> {
    channel
        .queue_bind(
            queue.into(),
            exchange.into(),
            key.into(),
            QueueBindOptions::default(),
            FieldTable::default(),
        )
        .await
}

/// Consumes the group's queue until shutdown. A lost connection is opened
/// again with a backoff, so a broker outage does not stop the service.
/// Unacknowledged events go back to the queue when a connection drops.
pub async fn consume<H: EventHandler>(
    cfg: AmqpConfig,
    opts: ConsumerOptions,
    handler: H,
    shutdown: Shutdown,
) {
    let stop = shutdown.wait();
    tokio::pin!(stop);
    let mut backoff = Duration::from_secs(1);
    loop {
        match run(&cfg, &opts, &handler, &mut backoff, stop.as_mut()).await {
            Ok(Ended::Stopped) => break,
            Ok(Ended::Closed) => tracing::warn!("event consumer channel closed, reconnecting"),
            Err(e) => tracing::warn!(error = %e, "event consumer disconnected, reconnecting"),
        }
        tokio::select! {
            () = &mut stop => break,
            () = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
    tracing::info!("event consumer stopped");
}

/// Why [`run`] returned without an error.
enum Ended {
    Stopped,
    Closed,
}

/// One connection's worth of consuming. Shutdown is checked only between
/// deliveries, so the event in hand is finished and acknowledged first.
async fn run<H: EventHandler, F: Future<Output = ()>>(
    cfg: &AmqpConfig,
    opts: &ConsumerOptions,
    handler: &H,
    backoff: &mut Duration,
    mut stop: Pin<&mut F>,
) -> lapin::Result<Ended> {
    let setup = async {
        let connection = connect(cfg, &opts.consumer).await?;
        let channel = connection.create_channel().await?;
        declare_topology(&channel, cfg.queue_type, opts).await?;
        channel
            .basic_qos(cfg.prefetch, BasicQosOptions::default())
            .await?;
        channel
            .confirm_select(ConfirmSelectOptions::default())
            .await?;
        let deliveries = channel
            .basic_consume(
                opts.queue().into(),
                opts.consumer.as_str().into(),
                BasicConsumeOptions::default(),
                FieldTable::default(),
            )
            .await?;
        lapin::Result::Ok((connection, channel, deliveries))
    };
    let (connection, channel, mut deliveries) = tokio::select! {
        () = stop.as_mut() => return Ok(Ended::Stopped),
        res = setup => res?,
    };
    tracing::info!(queue = %opts.queue(), consumer = %opts.consumer, "event consumer started");
    *backoff = Duration::from_secs(1);

    loop {
        let next = tokio::select! {
            () = stop.as_mut() => {
                // Unacknowledged prefetched events go back to the queue.
                let _ = connection.close(200, "shutdown".into()).await;
                return Ok(Ended::Stopped);
            }
            next = deliveries.next() => next,
        };
        let Some(delivery) = next else {
            return Ok(Ended::Closed);
        };
        process(&channel, opts, handler, delivery?).await?;
    }
}

async fn process<H: EventHandler>(
    channel: &Channel,
    opts: &ConsumerOptions,
    handler: &H,
    delivery: Delivery,
) -> lapin::Result<()> {
    let retries = retry_count(&delivery.properties);
    let outcome = match serde_json::from_slice::<EventEnvelope>(&delivery.data) {
        Ok(event) => handler.handle(&event).await,
        Err(e) => Err(HandleError::Reject(format!("undecodable: {e}"))),
    };
    let id = delivery
        .properties
        .message_id()
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    let deliveries = retries.saturating_add(1);

    match outcome {
        Ok(()) => {
            delivery.ack(BasicAckOptions::default()).await?;
        }
        Err(HandleError::Retry(reason)) if deliveries < opts.max_deliveries => {
            tracing::warn!(%id, deliveries, %reason, "event will be retried");
            retry(channel, opts, &delivery, deliveries).await?;
            delivery.ack(BasicAckOptions::default()).await?;
        }
        Err(err) => {
            tracing::error!(%id, deliveries, error = %err, "event moved to the dead-letter queue");
            delivery
                .reject(BasicRejectOptions { requeue: false })
                .await?;
        }
    }
    Ok(())
}

/// Copies the event to the retry queue, waiting for the broker's confirm
/// before the original is acknowledged.
async fn retry(
    channel: &Channel,
    opts: &ConsumerOptions,
    delivery: &Delivery,
    retries: u32,
) -> lapin::Result<()> {
    let mut headers = FieldTable::default();
    if let Some(source) = delivery.properties.headers() {
        for (key, value) in source.inner() {
            if !BROKER_DEATH_HEADERS
                .iter()
                .any(|h| key.as_str().starts_with(h))
            {
                headers.insert(key.clone(), value.clone());
            }
        }
    }
    headers.insert(
        RETRY_COUNT_HEADER.into(),
        AMQPValue::LongInt(i32::try_from(retries).unwrap_or(i32::MAX)),
    );
    let properties = delivery.properties.clone().with_headers(headers);
    let confirm = channel
        .basic_publish(
            ShortString::from(""),
            opts.retry_queue().into(),
            BasicPublishOptions::default(),
            &delivery.data,
            properties,
        )
        .await?
        .await?;
    if confirm.is_ack() {
        Ok(())
    } else {
        Err(lapin::ErrorKind::InvalidChannelState(
            lapin::ChannelState::Error,
            "retry publish was not confirmed",
        )
        .into())
    }
}

/// The `x-retry-count` header, read as any integer type: other clients may
/// write it with a different width.
fn retry_count(properties: &BasicProperties) -> u32 {
    let value = properties
        .headers()
        .as_ref()
        .and_then(|h| h.inner().get(RETRY_COUNT_HEADER).cloned());
    let n: i64 = match value {
        Some(AMQPValue::ShortShortInt(v)) => v.into(),
        Some(AMQPValue::ShortShortUInt(v)) => v.into(),
        Some(AMQPValue::ShortInt(v)) => v.into(),
        Some(AMQPValue::ShortUInt(v)) => v.into(),
        Some(AMQPValue::LongInt(v)) => v.into(),
        Some(AMQPValue::LongUInt(v)) => v.into(),
        Some(AMQPValue::LongLongInt(v)) => v,
        _ => 0,
    };
    u32::try_from(n).unwrap_or(0)
}

/// Integration tests against a real broker. They run only when
/// `TEST_AMQP_URL` is set (CI starts a RabbitMQ service; locally use
/// `docker compose -f deploy/compose/dev.yml up -d rabbitmq`).
#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use lapin::options::{ExchangeDeleteOptions, QueueDeleteOptions};
    use serde_json::json;

    use super::*;

    fn amqp_url() -> Option<String> {
        std::env::var("TEST_AMQP_URL").ok()
    }

    /// `TEST_AMQP_QUEUE_TYPE=classic` runs the tests on brokers without
    /// quorum queues (LavinMQ).
    fn config(url: String) -> AmqpConfig {
        let queue_type = match std::env::var("TEST_AMQP_QUEUE_TYPE").as_deref() {
            Ok("classic") => QueueType::Classic,
            _ => QueueType::Quorum,
        };
        AmqpConfig {
            url: Secret::new(url),
            queue_type,
            prefetch: 4,
        }
    }

    #[derive(Clone)]
    struct Recorder {
        seen: Arc<StdMutex<Vec<EventEnvelope>>>,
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
            retry_delay: Duration::from_millis(100),
            max_deliveries: 2,
            ..ConsumerOptions::new(stream, "test-group", "test-consumer".into())
        }
    }

    /// A channel with the topology declared, so events published before
    /// the consumer starts are kept.
    async fn setup(cfg: &AmqpConfig, opts: &ConsumerOptions) -> (Connection, Channel) {
        let conn = connect(cfg, "test").await.unwrap();
        let channel = conn.create_channel().await.unwrap();
        declare_topology(&channel, cfg.queue_type, opts)
            .await
            .unwrap();
        (conn, channel)
    }

    async fn depth(channel: &Channel, queue: &str) -> u32 {
        channel
            .queue_declare(
                queue.into(),
                QueueDeclareOptions {
                    passive: true,
                    ..QueueDeclareOptions::default()
                },
                FieldTable::default(),
            )
            .await
            .unwrap()
            .message_count()
    }

    async fn teardown(channel: &Channel, opts: &ConsumerOptions) {
        for q in [opts.queue(), opts.retry_queue(), opts.dead_letter_queue()] {
            let _ = channel
                .queue_delete(q.as_str().into(), QueueDeleteOptions::default())
                .await;
        }
        for x in [opts.stream.clone(), opts.dead_letter_exchange()] {
            let _ = channel
                .exchange_delete(x.as_str().into(), ExchangeDeleteOptions::default())
                .await;
        }
    }

    async fn run_until(
        cfg: &AmqpConfig,
        opts: ConsumerOptions,
        handler: Recorder,
        done: impl Fn(&Recorder) -> bool,
    ) {
        let (tx, shutdown) = Shutdown::manual();
        let probe = handler.clone();
        let task = tokio::spawn(consume(cfg.clone(), opts, handler, shutdown));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !done(&probe) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Let the last ack or reject reach the broker.
        tokio::time::sleep(Duration::from_millis(200)).await;
        tx.send(true).unwrap();
        task.await.unwrap();
    }

    fn stream_name() -> String {
        format!("test.{}", uuid::Uuid::now_v7())
    }

    #[tokio::test]
    async fn published_event_is_handled_and_acked() {
        let Some(url) = amqp_url() else { return };
        let cfg = config(url);
        let opts = options(&stream_name());
        let (_conn, channel) = setup(&cfg, &opts).await;
        let event = EventEnvelope::new("test.happened", "test", json!({"id": "1"}));

        let publisher = AmqpPublisher::new(&cfg, "test-publisher");
        publisher.publish(&opts.stream, &event).await.unwrap();

        let handler = Recorder::new(|| Ok(()));
        run_until(&cfg, opts.clone(), handler.clone(), |h| h.count() == 1).await;

        assert_eq!(handler.seen.lock().unwrap()[0], event);
        assert_eq!(depth(&channel, &opts.queue()).await, 0);
        assert_eq!(depth(&channel, &opts.dead_letter_queue()).await, 0);
        teardown(&channel, &opts).await;
    }

    #[tokio::test]
    async fn publishing_without_a_bound_queue_fails() {
        let Some(url) = amqp_url() else { return };
        let cfg = config(url);
        let stream = stream_name();
        let publisher = AmqpPublisher::new(&cfg, "test-publisher");

        let res = publisher
            .publish(&stream, &EventEnvelope::new("t", "test", json!({})))
            .await;

        assert!(res.is_err(), "an unroutable event must stay in the outbox");
        let conn = connect(&cfg, "test").await.unwrap();
        let channel = conn.create_channel().await.unwrap();
        let _ = channel
            .exchange_delete(stream.as_str().into(), ExchangeDeleteOptions::default())
            .await;
    }

    #[tokio::test]
    async fn rejected_event_goes_to_the_dead_letter_queue() {
        let Some(url) = amqp_url() else { return };
        let cfg = config(url);
        let opts = options(&stream_name());
        let (_conn, channel) = setup(&cfg, &opts).await;
        let publisher = AmqpPublisher::new(&cfg, "test-publisher");
        publisher
            .publish(&opts.stream, &EventEnvelope::new("t", "test", json!({})))
            .await
            .unwrap();

        let handler = Recorder::new(|| Err(HandleError::Reject("bad".into())));
        run_until(&cfg, opts.clone(), handler.clone(), |h| h.count() == 1).await;

        assert_eq!(depth(&channel, &opts.dead_letter_queue()).await, 1);
        assert_eq!(depth(&channel, &opts.queue()).await, 0);
        teardown(&channel, &opts).await;
    }

    #[tokio::test]
    async fn retried_event_comes_back_then_is_dead_lettered() {
        let Some(url) = amqp_url() else { return };
        let cfg = config(url);
        let opts = options(&stream_name());
        let (_conn, channel) = setup(&cfg, &opts).await;
        let publisher = AmqpPublisher::new(&cfg, "test-publisher");
        publisher
            .publish(&opts.stream, &EventEnvelope::new("t", "test", json!({})))
            .await
            .unwrap();

        let handler = Recorder::new(|| Err(HandleError::Retry("db down".into())));
        run_until(&cfg, opts.clone(), handler.clone(), |h| h.count() >= 2).await;

        // The first delivery goes to the retry queue and comes back after
        // retry_delay; at max_deliveries (2) it is dead-lettered.
        assert_eq!(handler.count(), 2);
        assert_eq!(depth(&channel, &opts.dead_letter_queue()).await, 1);
        assert_eq!(depth(&channel, &opts.retry_queue()).await, 0);
        assert_eq!(depth(&channel, &opts.queue()).await, 0);
        teardown(&channel, &opts).await;
    }

    #[tokio::test]
    async fn undecodable_message_is_rejected() {
        let Some(url) = amqp_url() else { return };
        let cfg = config(url);
        let opts = options(&stream_name());
        let (_conn, channel) = setup(&cfg, &opts).await;
        channel
            .basic_publish(
                opts.stream.as_str().into(),
                "t".into(),
                BasicPublishOptions::default(),
                b"not json",
                BasicProperties::default(),
            )
            .await
            .unwrap();

        let handler = Recorder::new(|| Ok(()));
        let (tx, shutdown) = Shutdown::manual();
        let task = tokio::spawn(consume(
            cfg.clone(),
            opts.clone(),
            handler.clone(),
            shutdown,
        ));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while depth(&channel, &opts.dead_letter_queue()).await == 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tx.send(true).unwrap();
        task.await.unwrap();

        assert_eq!(
            handler.count(),
            0,
            "the handler never sees a broken message"
        );
        assert_eq!(depth(&channel, &opts.dead_letter_queue()).await, 1);
        teardown(&channel, &opts).await;
    }

    #[test]
    fn retry_count_reads_any_integer_width() {
        let mut headers = FieldTable::default();
        headers.insert(RETRY_COUNT_HEADER.into(), AMQPValue::LongLongInt(3));
        let props = BasicProperties::default().with_headers(headers);
        assert_eq!(retry_count(&props), 3);
        assert_eq!(retry_count(&BasicProperties::default()), 0);
    }

    #[test]
    fn classic_queues_carry_no_queue_type() {
        assert!(QueueType::Classic.arguments().inner().is_empty());
        assert_eq!(
            QueueType::Quorum.arguments().inner().get("x-queue-type"),
            Some(&long_string("quorum"))
        );
    }
}
