//! Logs, traces and error reports.
//!
//! Every backend is an adapter chosen by configuration, so the same binary
//! runs on free SaaS plans and on enterprise or AWS services:
//!
//! | Concern | Port | Adapters |
//! | --- | --- | --- |
//! | log sink | `tracing` `Layer` | `stdout` (collected by the platform: Vector, Fluent Bit, CloudWatch agent), `opensearch` (Bonsai, Amazon OpenSearch Service, Elasticsearch), `both` |
//! | traces | OTLP over HTTP | any OTLP endpoint: Grafana Cloud, an OpenTelemetry Collector, AWS Distro for OpenTelemetry |
//! | error tracking | Sentry protocol | sentry.io, self-hosted Sentry |
//!
//! Best practice is `stdout` with a collector run by the platform: the app
//! does not know where logs go and a slow log backend cannot slow it down.
//! COMPROMISE (cost): the fly.io setup keeps to three machines (the Free plan
//! cap), leaving no room for a collector, so services ship logs themselves.
//!
//! Credentials (OpenSearch URL, OTLP auth header, Sentry DSN) come only from
//! environment variables.

mod opensearch;
mod otlp;
pub mod propagation;

use std::collections::HashMap;

use sentry::integrations::tracing::{BreadcrumbLayer, ErrorLayer};
use serde::Deserialize;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, Registry, fmt};

use crate::secret::Secret;

pub use opensearch::OpenSearchConfig;

#[derive(Debug, Clone, Deserialize)]
pub struct TelemetryConfig {
    pub log: LogConfig,
    /// Traces over OTLP. Absent means tracing export is off.
    #[serde(default)]
    pub otlp: Option<OtlpConfig>,
    /// Error tracking. Absent means off.
    #[serde(default)]
    pub sentry: Option<SentryConfig>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    Pretty,
    Json,
}

/// Where log lines go.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LogSink {
    /// Standard output. The platform collects it.
    #[default]
    Stdout,
    /// Straight to an OpenSearch or Elasticsearch `_bulk` endpoint.
    #[serde(alias = "elasticsearch")]
    Opensearch,
    /// Both of the above.
    Both,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LogConfig {
    /// Format on stdout. The OpenSearch adapter always sends JSON.
    pub format: LogFormat,
    /// `EnvFilter` directives, for example `info,tower_http=debug`.
    pub filter: String,
    #[serde(default)]
    pub sink: LogSink,
    /// Required when `sink` is `opensearch` or `both`.
    #[serde(default)]
    pub opensearch: Option<OpenSearchConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OtlpConfig {
    /// Base URL; `/v1/traces` is appended. For example
    /// `https://otlp-gateway-prod-ap-northeast-0.grafana.net/otlp`.
    pub endpoint: String,
    /// Extra headers, usually `authorization`. Secret.
    #[serde(default)]
    pub headers: Option<Secret<HashMap<String, String>>>,
    /// Share of traces to keep, 0.0 to 1.0.
    #[serde(default = "default_sample_ratio")]
    pub sample_ratio: f64,
}

fn default_sample_ratio() -> f64 {
    1.0
}

#[derive(Debug, Clone, Deserialize)]
pub struct SentryConfig {
    pub dsn: Secret<String>,
    /// Shown in Sentry, for example `fly` or `k8s`.
    #[serde(default)]
    pub environment: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum TelemetryError {
    #[error("invalid log filter {filter:?}: {source}")]
    Filter {
        filter: String,
        #[source]
        source: tracing_subscriber::filter::ParseError,
    },
    #[error("log.sink is {0:?} but log.opensearch is not configured")]
    MissingOpenSearch(LogSink),
    #[error("OpenSearch adapter: {0}")]
    OpenSearch(String),
    #[error("OTLP exporter: {0}")]
    Otlp(String),
    #[error("a global tracing subscriber is already installed")]
    AlreadyInstalled(#[from] tracing_subscriber::util::TryInitError),
}

/// Flushes and stops the adapters. Call [`TelemetryGuard::shutdown`] at the
/// end of `main` so buffered logs and spans are not lost.
#[must_use = "dropping the guard skips the final flush"]
pub struct TelemetryGuard {
    opensearch: Option<opensearch::Handle>,
    tracer: Option<opentelemetry_sdk::trace::SdkTracerProvider>,
    sentry: Option<sentry::ClientInitGuard>,
}

impl TelemetryGuard {
    pub async fn shutdown(self) {
        if let Some(handle) = self.opensearch {
            handle.shutdown().await;
        }
        let tracer = self.tracer;
        let sentry = self.sentry;
        // Both flush with blocking calls.
        let _ = tokio::task::spawn_blocking(move || {
            if let Some(provider) = tracer
                && let Err(e) = provider.shutdown()
            {
                eprintln!("telemetry: OTLP shutdown failed: {e}");
            }
            drop(sentry);
        })
        .await;
    }
}

/// Installs the global subscriber and the configured adapters.
///
/// Call it once, at the top of `main`, inside the Tokio runtime. `service`
/// names the service in log documents, traces and error reports.
pub fn init(
    service: &'static str,
    cfg: &TelemetryConfig,
) -> Result<TelemetryGuard, TelemetryError> {
    let log = &cfg.log;
    let mut layers: Vec<Box<dyn Layer<Registry> + Send + Sync>> = Vec::new();

    if matches!(log.sink, LogSink::Stdout | LogSink::Both) {
        let filter = env_filter(&log.filter)?;
        let layer = match log.format {
            LogFormat::Pretty => fmt::layer().with_filter(filter).boxed(),
            LogFormat::Json => fmt::layer()
                .json()
                .flatten_event(true)
                .with_current_span(true)
                .with_filter(filter)
                .boxed(),
        };
        layers.push(layer);
    }

    let mut opensearch_handle = None;
    if matches!(log.sink, LogSink::Opensearch | LogSink::Both) {
        let os_cfg = log
            .opensearch
            .as_ref()
            .ok_or(TelemetryError::MissingOpenSearch(log.sink))?;
        // The shipper's own HTTP client must not log into itself.
        let filter = env_filter(&format!(
            "{},hyper=off,hyper_util=off,reqwest=off,h2=off,rustls=off",
            log.filter
        ))?;
        let (make_writer, handle) = opensearch::start(service, os_cfg)?;
        layers.push(
            fmt::layer()
                .json()
                .flatten_event(true)
                .with_current_span(true)
                .with_writer(make_writer)
                .with_filter(filter)
                .boxed(),
        );
        opensearch_handle = Some(handle);
    }

    let mut tracer = None;
    if let Some(otlp_cfg) = &cfg.otlp {
        let (layer, provider) = otlp::layer(service, otlp_cfg)?;
        layers.push(layer);
        tracer = Some(provider);
    }

    let sentry_guard = cfg.sentry.as_ref().map(|s| {
        // Error-level events become Sentry issues; info and above ride along
        // as breadcrumbs for context.
        layers.push(ErrorLayer::new().with_filter(LevelFilter::ERROR).boxed());
        layers.push(
            BreadcrumbLayer::new()
                .with_filter(LevelFilter::INFO)
                .boxed(),
        );
        let mut options = sentry::ClientOptions::new().server_name(service);
        if let Some(release) = sentry::release_name!() {
            options = options.release(release);
        }
        if let Some(env) = &s.environment {
            options = options.environment(env.clone());
        }
        sentry::init((s.dsn.expose().as_str(), options))
    });

    tracing_subscriber::registry().with(layers).try_init()?;

    tracing::info!(
        service,
        sink = ?log.sink,
        otlp = cfg.otlp.is_some(),
        sentry = cfg.sentry.is_some(),
        "telemetry ready"
    );
    Ok(TelemetryGuard {
        opensearch: opensearch_handle,
        tracer,
        sentry: sentry_guard,
    })
}

fn env_filter(directives: &str) -> Result<EnvFilter, TelemetryError> {
    EnvFilter::try_new(directives).map_err(|source| TelemetryError::Filter {
        filter: directives.to_string(),
        source,
    })
}
