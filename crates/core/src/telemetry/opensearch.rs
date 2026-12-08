//! Log adapter that writes to OpenSearch or Elasticsearch with the `_bulk`
//! API: Bonsai, Amazon OpenSearch Service (basic auth with fine-grained
//! access control), Elastic Cloud.
//!
//! How it works:
//!
//! - The `tracing` JSON formatter writes each event into a bounded channel.
//!   Logging never blocks: when the channel is full the line is dropped and
//!   counted, so a slow or broken log backend cannot stall requests.
//! - A background task sends batches to `_bulk`, retries transient failures,
//!   and flushes what is left on shutdown.
//! - One index per service and UTC day: `<prefix>-<service>-YYYY.MM.DD`.
//!   Retention deletes whole indices older than `retention_days`, which is
//!   much cheaper than deleting documents.
//!
//! Retention normally belongs to the cluster (OpenSearch ISM or Elasticsearch
//! ILM, see docs). COMPROMISE: ISM availability on free plans is not
//! guaranteed, so each service also deletes its own expired indices at start
//! and once a day. Set `retention_days: 0` to leave retention to the cluster.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Deserialize;
use time::macros::format_description;
use time::{Date, OffsetDateTime};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing_subscriber::fmt::MakeWriter;
use url::Url;

use super::TelemetryError;
use crate::secret::Secret;

#[derive(Debug, Clone, Deserialize)]
pub struct OpenSearchConfig {
    /// Cluster URL, credentials included:
    /// `https://user:password@host` (Bonsai gives it in this form). Secret.
    pub url: Secret<String>,
    #[serde(default = "defaults::index_prefix")]
    pub index_prefix: String,
    /// Days to keep, today included. 0 disables app-side deletion.
    #[serde(default = "defaults::retention_days")]
    pub retention_days: u32,
    #[serde(default = "defaults::batch_size")]
    pub batch_size: usize,
    #[serde(default = "defaults::flush_interval_ms")]
    pub flush_interval_ms: u64,
    /// Lines held in memory at most. Beyond this, new lines are dropped.
    #[serde(default = "defaults::buffer_capacity")]
    pub buffer_capacity: usize,
    #[serde(default = "defaults::request_timeout_secs")]
    pub request_timeout_secs: u64,
}

mod defaults {
    pub fn index_prefix() -> String {
        "logs".to_string()
    }
    pub fn retention_days() -> u32 {
        3
    }
    pub fn batch_size() -> usize {
        500
    }
    pub fn flush_interval_ms() -> u64 {
        2_000
    }
    pub fn buffer_capacity() -> usize {
        10_000
    }
    pub fn request_timeout_secs() -> u64 {
        10
    }
}

const MAX_ATTEMPTS: u32 = 3;
const RETENTION_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Starts the background shipper. Must run inside a Tokio runtime.
pub(super) fn start(
    service: &'static str,
    cfg: &OpenSearchConfig,
) -> Result<(ChannelMakeWriter, Handle), TelemetryError> {
    let client = Client::new(service, cfg)?;
    let (tx, rx) = mpsc::channel(cfg.buffer_capacity.max(1));
    let (stop_tx, stop_rx) = watch::channel(false);
    let dropped = Arc::new(AtomicU64::new(0));

    let shipper = Shipper {
        client,
        rx,
        stop: stop_rx,
        batch_size: cfg.batch_size.max(1),
        flush_every: Duration::from_millis(cfg.flush_interval_ms.max(100)),
        retention_days: cfg.retention_days,
        dropped: dropped.clone(),
    };
    let task = tokio::spawn(shipper.run());

    Ok((
        ChannelMakeWriter { tx, dropped },
        Handle {
            stop: stop_tx,
            task,
        },
    ))
}

/// Stops the shipper after a final flush.
pub(super) struct Handle {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Handle {
    pub(super) async fn shutdown(self) {
        let _ = self.stop.send(true);
        if tokio::time::timeout(SHUTDOWN_TIMEOUT, self.task)
            .await
            .is_err()
        {
            eprintln!("telemetry: OpenSearch flush did not finish in {SHUTDOWN_TIMEOUT:?}");
        }
    }
}

/// `MakeWriter` for the JSON formatter: one writer per event, sent as one
/// line into the channel when the writer is dropped.
#[derive(Clone)]
pub(super) struct ChannelMakeWriter {
    tx: mpsc::Sender<Vec<u8>>,
    dropped: Arc<AtomicU64>,
}

impl<'a> MakeWriter<'a> for ChannelMakeWriter {
    type Writer = LineWriter;

    fn make_writer(&'a self) -> Self::Writer {
        LineWriter {
            buf: Vec::with_capacity(256),
            tx: self.tx.clone(),
            dropped: self.dropped.clone(),
        }
    }
}

pub(super) struct LineWriter {
    buf: Vec<u8>,
    tx: mpsc::Sender<Vec<u8>>,
    dropped: Arc<AtomicU64>,
}

impl io::Write for LineWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for LineWriter {
    fn drop(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        let line = std::mem::take(&mut self.buf);
        if self.tx.try_send(line).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

struct Shipper {
    client: Client,
    rx: mpsc::Receiver<Vec<u8>>,
    stop: watch::Receiver<bool>,
    batch_size: usize,
    flush_every: Duration,
    retention_days: u32,
    dropped: Arc<AtomicU64>,
}

impl Shipper {
    async fn run(mut self) {
        let mut batch: Vec<Vec<u8>> = Vec::with_capacity(self.batch_size);
        let mut flush_tick = tokio::time::interval(self.flush_every);
        let mut retention_tick = tokio::time::interval(RETENTION_EVERY);
        // The first tick completes at once: clean up at startup.
        retention_tick.tick().await;
        self.apply_retention().await;

        loop {
            tokio::select! {
                line = self.rx.recv() => match line {
                    Some(line) => {
                        batch.push(line);
                        if batch.len() >= self.batch_size {
                            self.flush(&mut batch).await;
                        }
                    }
                    None => break,
                },
                _ = flush_tick.tick() => self.flush(&mut batch).await,
                _ = retention_tick.tick() => self.apply_retention().await,
                _ = self.stop.changed() => break,
            }
        }

        // Drain whatever is still buffered, then send it.
        while let Ok(line) = self.rx.try_recv() {
            batch.push(line);
        }
        self.flush(&mut batch).await;
    }

    async fn apply_retention(&self) {
        if self.retention_days == 0 {
            return;
        }
        if let Err(e) = self
            .client
            .delete_expired(self.retention_days, today())
            .await
        {
            eprintln!("telemetry: OpenSearch retention failed: {e}");
        }
    }

    async fn flush(&self, batch: &mut Vec<Vec<u8>>) {
        let dropped = self.dropped.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            eprintln!("telemetry: dropped {dropped} log lines (buffer full)");
        }
        if batch.is_empty() {
            return;
        }
        let body = self.client.bulk_body(batch, today());
        batch.clear();
        if let Err(e) = self.client.send_bulk(body).await {
            eprintln!("telemetry: OpenSearch bulk failed, batch dropped: {e}");
        }
    }
}

fn today() -> Date {
    OffsetDateTime::now_utc().date()
}

struct Client {
    http: reqwest::Client,
    base: Url,
    username: String,
    password: Option<String>,
    index_base: String,
    service: &'static str,
}

impl Client {
    fn new(service: &'static str, cfg: &OpenSearchConfig) -> Result<Self, TelemetryError> {
        let mut base = Url::parse(cfg.url.expose())
            .map_err(|e| TelemetryError::OpenSearch(format!("invalid url: {e}")))?;
        let username = percent_decode(base.username());
        let password = base.password().map(percent_decode);
        // Credentials go in the Authorization header, never in logged URLs.
        let _ = base.set_username("");
        let _ = base.set_password(None);

        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(cfg.request_timeout_secs))
            .build()
            .map_err(|e| TelemetryError::OpenSearch(e.to_string()))?;

        Ok(Self {
            http,
            base,
            username,
            password,
            index_base: format!("{}-{}", cfg.index_prefix, service),
            service,
        })
    }

    fn index_for(&self, day: Date) -> String {
        let fmt = format_description!("[year].[month].[day]");
        // Formatting a Date with this description cannot fail.
        format!(
            "{}-{}",
            self.index_base,
            day.format(&fmt).unwrap_or_default()
        )
    }

    /// NDJSON for `_bulk`. Each line from the formatter is a JSON object;
    /// the service name is added as its first field.
    fn bulk_body(&self, lines: &[Vec<u8>], day: Date) -> Vec<u8> {
        let action = format!("{{\"index\":{{\"_index\":\"{}\"}}}}\n", self.index_for(day));
        let service_field = format!("{{\"service\":\"{}\",", self.service);
        let mut body = Vec::with_capacity(lines.iter().map(|l| l.len() + 128).sum());
        for line in lines {
            let line = trim_newline(line);
            if line.first() != Some(&b'{') || line.len() < 2 {
                continue;
            }
            body.extend_from_slice(action.as_bytes());
            if line == b"{}" {
                body.extend_from_slice(format!("{{\"service\":\"{}\"}}", self.service).as_bytes());
            } else {
                body.extend_from_slice(service_field.as_bytes());
                body.extend_from_slice(&line[1..]);
            }
            body.push(b'\n');
        }
        body
    }

    fn request(
        &self,
        method: reqwest::Method,
        path: &str,
    ) -> Result<reqwest::RequestBuilder, String> {
        let url = self.base.join(path).map_err(|e| e.to_string())?;
        let req = self.http.request(method, url);
        Ok(if self.username.is_empty() {
            req
        } else {
            req.basic_auth(&self.username, self.password.as_deref())
        })
    }

    async fn send_bulk(&self, body: Vec<u8>) -> Result<(), String> {
        if body.is_empty() {
            return Ok(());
        }
        let mut delay = Duration::from_millis(500);
        let mut last_err = String::new();
        for attempt in 1..=MAX_ATTEMPTS {
            let res = self
                .request(reqwest::Method::POST, "_bulk")?
                .header("content-type", "application/x-ndjson")
                .body(body.clone())
                .send()
                .await;
            match res {
                Ok(r) if r.status().is_success() => {
                    // Item-level failures (mapping errors) are not retried.
                    let text = r.text().await.unwrap_or_default();
                    if text.contains("\"errors\":true") {
                        eprintln!("telemetry: OpenSearch rejected some log documents");
                    }
                    return Ok(());
                }
                Ok(r) if r.status().is_server_error() || r.status().as_u16() == 429 => {
                    last_err = format!("HTTP {}", r.status());
                }
                Ok(r) => return Err(format!("HTTP {}", r.status())),
                Err(e) => last_err = e.to_string(),
            }
            if attempt < MAX_ATTEMPTS {
                tokio::time::sleep(delay).await;
                delay *= 2;
            }
        }
        Err(last_err)
    }

    /// Deletes this service's daily indices older than `retention_days`.
    async fn delete_expired(&self, retention_days: u32, today: Date) -> Result<(), String> {
        let pattern = format!("_cat/indices/{}-*?format=json&h=index", self.index_base);
        let res = self
            .request(reqwest::Method::GET, &pattern)?
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if res.status().as_u16() == 404 {
            return Ok(());
        }
        if !res.status().is_success() {
            return Err(format!("listing indices: HTTP {}", res.status()));
        }
        let rows: Vec<serde_json::Value> = res.json().await.map_err(|e| e.to_string())?;
        let names = rows
            .iter()
            .filter_map(|r| r.get("index").and_then(|v| v.as_str()));
        for index in expired(names, &self.index_base, retention_days, today) {
            let res = self
                .request(reqwest::Method::DELETE, &index)?
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if !res.status().is_success() {
                return Err(format!("deleting {index}: HTTP {}", res.status()));
            }
        }
        Ok(())
    }
}

/// Names among `indices` that belong to `index_base` and are older than the
/// retention window. Indices whose suffix is not a date are left alone.
fn expired<'a>(
    indices: impl Iterator<Item = &'a str>,
    index_base: &str,
    retention_days: u32,
    today: Date,
) -> Vec<String> {
    let fmt = format_description!("[year].[month].[day]");
    let Some(oldest_kept) = today.checked_sub(time::Duration::days(i64::from(retention_days) - 1))
    else {
        return Vec::new();
    };
    indices
        .filter_map(|name| {
            let suffix = name.strip_prefix(index_base)?.strip_prefix('-')?;
            let day = Date::parse(suffix, &fmt).ok()?;
            (day < oldest_kept).then(|| name.to_string())
        })
        .collect()
}

fn trim_newline(line: &[u8]) -> &[u8] {
    let mut end = line.len();
    while end > 0 && matches!(line[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    &line[..end]
}

fn percent_decode(s: &str) -> String {
    url::form_urlencoded::parse(format!("x={s}").as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::Router;
    use axum::extract::{Path, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{delete, get, post};
    use time::macros::date;

    use super::*;

    fn cfg(url: String) -> OpenSearchConfig {
        OpenSearchConfig {
            url: Secret::new(url),
            index_prefix: "logs".into(),
            retention_days: 3,
            batch_size: 2,
            flush_interval_ms: 100,
            buffer_capacity: 10,
            request_timeout_secs: 2,
        }
    }

    #[test]
    fn bulk_body_adds_action_and_service() {
        let client = Client::new("user", &cfg("http://u:p%40ss@localhost:9200".into())).unwrap();
        assert_eq!(client.username, "u");
        assert_eq!(client.password.as_deref(), Some("p@ss"));
        assert_eq!(client.base.as_str(), "http://localhost:9200/");

        let lines = vec![b"{\"level\":\"INFO\"}\n".to_vec(), b"not json\n".to_vec()];
        let body = String::from_utf8(client.bulk_body(&lines, date!(2026 - 12 - 08))).unwrap();
        assert_eq!(
            body,
            "{\"index\":{\"_index\":\"logs-user-2026.12.08\"}}\n{\"service\":\"user\",\"level\":\"INFO\"}\n"
        );
    }

    #[test]
    fn retention_keeps_today_and_previous_days() {
        let names = [
            "logs-user-2026.12.08",
            "logs-user-2026.12.06",
            "logs-user-2026.12.05",
            "logs-user-2026.11.30",
            "logs-board-2026.11.30",
            "logs-user-archive",
        ];
        let old = expired(names.into_iter(), "logs-user", 3, date!(2026 - 12 - 08));
        assert_eq!(old, vec!["logs-user-2026.12.05", "logs-user-2026.11.30"]);
    }

    #[derive(Clone, Default)]
    struct Fake {
        bulks: Arc<Mutex<Vec<(String, String)>>>,
        deleted: Arc<Mutex<Vec<String>>>,
    }

    async fn fake_cluster() -> (String, Fake) {
        let fake = Fake::default();
        let app = Router::new()
            .route(
                "/_bulk",
                post(
                    |State(f): State<Fake>, headers: HeaderMap, body: String| async move {
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_string();
                        f.bulks.lock().unwrap().push((auth, body));
                        "{\"errors\":false}"
                    },
                ),
            )
            .route(
                "/_cat/indices/{pattern}",
                get(|| async {
                    r#"[{"index":"logs-user-2000.01.01"},{"index":"logs-user-2999.01.01"}]"#
                }),
            )
            .route(
                "/{index}",
                delete(
                    |State(f): State<Fake>, Path(index): Path<String>| async move {
                        f.deleted.lock().unwrap().push(index);
                        StatusCode::OK
                    },
                ),
            )
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://elastic:secret@{addr}"), fake)
    }

    #[tokio::test]
    async fn ships_lines_and_flushes_on_shutdown() {
        let (url, fake) = fake_cluster().await;
        let (make_writer, handle) = start("user", &cfg(url)).unwrap();

        for i in 0..3 {
            let mut w = make_writer.make_writer();
            io::Write::write_all(&mut w, format!("{{\"n\":{i}}}\n").as_bytes()).unwrap();
        }
        handle.shutdown().await;

        let bulks = fake.bulks.lock().unwrap().clone();
        let docs: usize = bulks.iter().map(|(_, b)| b.lines().count() / 2).sum();
        assert_eq!(docs, 3);
        // "elastic:secret" in base64
        assert!(
            bulks
                .iter()
                .all(|(auth, _)| auth == "Basic ZWxhc3RpYzpzZWNyZXQ=")
        );
        assert_eq!(
            *fake.deleted.lock().unwrap(),
            vec!["logs-user-2000.01.01".to_string()]
        );
    }

    #[tokio::test]
    async fn full_buffer_drops_instead_of_blocking() {
        let (tx, _rx) = mpsc::channel(1);
        let maker = ChannelMakeWriter {
            tx,
            dropped: Arc::new(AtomicU64::new(0)),
        };
        for _ in 0..3 {
            let mut w = maker.make_writer();
            io::Write::write_all(&mut w, b"{}").unwrap();
        }
        assert_eq!(maker.dropped.load(Ordering::Relaxed), 2);
    }
}
