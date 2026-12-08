//! Logging setup with `tracing`.
//!
//! `pretty` is for people reading a terminal, `json` is for log collectors
//! (the counterpart of the logstash encoder in the original project).
//! OpenTelemetry export is added in a later step.

use serde::Deserialize;
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    Pretty,
    Json,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LogConfig {
    pub format: LogFormat,
    /// `EnvFilter` directives, for example `info,tower_http=debug`.
    pub filter: String,
}

#[derive(Debug, thiserror::Error)]
pub enum TelemetryError {
    #[error("invalid log filter {filter:?}: {source}")]
    Filter {
        filter: String,
        #[source]
        source: tracing_subscriber::filter::ParseError,
    },
    #[error("a global tracing subscriber is already installed")]
    AlreadyInstalled(#[from] tracing_subscriber::util::TryInitError),
}

/// Installs the global subscriber. Call it once, at the top of `main`.
pub fn init(cfg: &LogConfig) -> Result<(), TelemetryError> {
    let filter = EnvFilter::try_new(&cfg.filter).map_err(|source| TelemetryError::Filter {
        filter: cfg.filter.clone(),
        source,
    })?;
    let registry = tracing_subscriber::registry().with(filter);
    match cfg.format {
        LogFormat::Pretty => registry.with(fmt::layer()).try_init()?,
        LogFormat::Json => registry
            .with(
                fmt::layer()
                    .json()
                    .flatten_event(true)
                    .with_current_span(true),
            )
            .try_init()?,
    }
    Ok(())
}
