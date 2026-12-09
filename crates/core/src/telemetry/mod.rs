//! Logs, traces and error reports.
//!
//! Every backend is an adapter chosen by configuration, so the same binary
//! runs on free SaaS plans and on enterprise or AWS services:
//!
//! | Concern | Port | Adapters |
//! | --- | --- | --- |
//! | log sinks (any combination) | `tracing` `Layer` | `stdout` (collected by the platform: Grafana Alloy, Vector, Fluent Bit, CloudWatch agent), `otlp` (Grafana Cloud Loki, an OpenTelemetry Collector), `opensearch` (Bonsai, Amazon OpenSearch Service, Elasticsearch) |
//! | traces | OTLP over HTTP | any OTLP endpoint: Grafana Cloud Tempo, an OpenTelemetry Collector, AWS Distro for OpenTelemetry |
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

/// Where log lines go: any combination of the sinks below.
///
/// Written as a comma-separated string (`stdout,otlp`), which also works in
/// an environment variable, or as a YAML list. `both` means
/// `stdout,opensearch` and is kept for older configs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogSinks {
    /// Standard output. The platform collects it.
    pub stdout: bool,
    /// OTLP logs to the `telemetry.otlp` endpoint, with the trace and span
    /// ids of the current span, so a log line links to its trace.
    pub otlp: bool,
    /// Straight to an OpenSearch or Elasticsearch `_bulk` endpoint.
    pub opensearch: bool,
}

impl Default for LogSinks {
    fn default() -> Self {
        Self {
            stdout: true,
            otlp: false,
            opensearch: false,
        }
    }
}

impl LogSinks {
    fn parse<'a>(items: impl IntoIterator<Item = &'a str>) -> Result<Self, String> {
        let mut s = Self {
            stdout: false,
            otlp: false,
            opensearch: false,
        };
        for item in items {
            match item.trim().to_ascii_lowercase().as_str() {
                "" => {}
                "stdout" => s.stdout = true,
                "otlp" => s.otlp = true,
                "opensearch" | "elasticsearch" => s.opensearch = true,
                "both" => {
                    s.stdout = true;
                    s.opensearch = true;
                }
                other => {
                    return Err(format!(
                        "unknown log sink {other:?}; use stdout, otlp, opensearch"
                    ));
                }
            }
        }
        if !(s.stdout || s.otlp || s.opensearch) {
            return Err("log.sink names no sink".into());
        }
        Ok(s)
    }
}

impl<'de> Deserialize<'de> for LogSinks {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            One(String),
            Many(Vec<String>),
        }
        let parsed = match Raw::deserialize(d)? {
            Raw::One(s) => LogSinks::parse(s.split(',')),
            Raw::Many(v) => LogSinks::parse(v.iter().map(String::as_str)),
        };
        parsed.map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct LogConfig {
    /// Format on stdout. The OpenSearch adapter always sends JSON.
    pub format: LogFormat,
    /// `EnvFilter` directives, for example `info,tower_http=debug`.
    pub filter: String,
    #[serde(default)]
    pub sink: LogSinks,
    /// Required when `sink` includes `opensearch`.
    #[serde(default)]
    pub opensearch: Option<OpenSearchConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OtlpConfig {
    /// Base URL; `/v1/traces` and `/v1/logs` are appended. For example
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
    #[error("log.sink includes opensearch but log.opensearch is not configured")]
    MissingOpenSearch,
    #[error("log.sink includes otlp but telemetry.otlp is not configured")]
    MissingOtlp,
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
    logger: Option<opentelemetry_sdk::logs::SdkLoggerProvider>,
    sentry: Option<sentry::ClientInitGuard>,
}

impl TelemetryGuard {
    pub async fn shutdown(self) {
        if let Some(handle) = self.opensearch {
            handle.shutdown().await;
        }
        let tracer = self.tracer;
        let logger = self.logger;
        let sentry = self.sentry;
        // All flush with blocking calls.
        let _ = tokio::task::spawn_blocking(move || {
            if let Some(provider) = tracer
                && let Err(e) = provider.shutdown()
            {
                eprintln!("telemetry: OTLP trace shutdown failed: {e}");
            }
            if let Some(provider) = logger
                && let Err(e) = provider.shutdown()
            {
                eprintln!("telemetry: OTLP log shutdown failed: {e}");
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

    if log.sink.stdout {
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
    if log.sink.opensearch {
        let os_cfg = log
            .opensearch
            .as_ref()
            .ok_or(TelemetryError::MissingOpenSearch)?;
        let filter = shipper_filter(&log.filter)?;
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

    let mut logger = None;
    if log.sink.otlp {
        let otlp_cfg = cfg.otlp.as_ref().ok_or(TelemetryError::MissingOtlp)?;
        let (layer, provider) = otlp::log_layer(service, otlp_cfg, shipper_filter(&log.filter)?)?;
        layers.push(layer);
        logger = Some(provider);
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
        logger,
        sentry: sentry_guard,
    })
}

/// Filter for sinks that ship logs over HTTP: the shipper's own HTTP client
/// must not log into itself.
fn shipper_filter(directives: &str) -> Result<EnvFilter, TelemetryError> {
    env_filter(&format!(
        "{directives},hyper=off,hyper_util=off,reqwest=off,h2=off,rustls=off,opentelemetry=off,opentelemetry_sdk=off,opentelemetry_otlp=off"
    ))
}

fn env_filter(directives: &str) -> Result<EnvFilter, TelemetryError> {
    EnvFilter::try_new(directives).map_err(|source| TelemetryError::Filter {
        filter: directives.to_string(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sinks(json: &str) -> Result<LogSinks, serde_json::Error> {
        serde_json::from_str(json)
    }

    #[test]
    fn sinks_parse_from_a_comma_list_or_an_array() {
        let s = sinks(r#""stdout, otlp""#).unwrap();
        assert!(s.stdout && s.otlp && !s.opensearch);
        let s = sinks(r#"["otlp","opensearch"]"#).unwrap();
        assert!(!s.stdout && s.otlp && s.opensearch);
    }

    #[test]
    fn both_and_elasticsearch_keep_their_old_meaning() {
        let s = sinks(r#""both""#).unwrap();
        assert!(s.stdout && s.opensearch && !s.otlp);
        assert!(sinks(r#""elasticsearch""#).unwrap().opensearch);
    }

    #[test]
    fn unknown_or_empty_sinks_are_rejected() {
        assert!(sinks(r#""stdout,loki""#).is_err());
        assert!(sinks(r#"" ""#).is_err());
    }

    #[test]
    fn default_is_stdout_only() {
        assert_eq!(
            LogSinks::default(),
            LogSinks {
                stdout: true,
                otlp: false,
                opensearch: false
            }
        );
    }
}
