//! OTLP export of traces and logs. Works with any OTLP/HTTP endpoint, so
//! moving from Grafana Cloud to an OpenTelemetry Collector or AWS Distro for
//! OpenTelemetry is a configuration change.

use opentelemetry::KeyValue;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{Sampler, SdkTracerProvider};
use tracing_subscriber::{EnvFilter, Layer, Registry};

use super::{OtlpConfig, TelemetryError};

type BoxedLayer = Box<dyn Layer<Registry> + Send + Sync>;

pub(super) fn layer(
    service: &'static str,
    cfg: &OtlpConfig,
) -> Result<(BoxedLayer, SdkTracerProvider), TelemetryError> {
    let (endpoint, headers) = target(cfg, "traces");
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_endpoint(endpoint)
        .with_headers(headers)
        .build()
        .map_err(|e| TelemetryError::Otlp(e.to_string()))?;

    let provider = SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(
            cfg.sample_ratio,
        ))))
        .with_resource(resource(service))
        .build();

    // W3C `traceparent`, so a trace crosses the edge and every service.
    opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
    opentelemetry::global::set_tracer_provider(provider.clone());

    let tracer = provider.tracer(service);
    let layer = tracing_opentelemetry::layer().with_tracer(tracer).boxed();
    Ok((layer, provider))
}

/// Log records over OTLP. Each record carries the trace and span ids of the
/// span it was written in, so the log backend can link it to the trace.
pub(super) fn log_layer(
    service: &'static str,
    cfg: &OtlpConfig,
    filter: EnvFilter,
) -> Result<(BoxedLayer, SdkLoggerProvider), TelemetryError> {
    let (endpoint, headers) = target(cfg, "logs");
    let exporter = opentelemetry_otlp::LogExporter::builder()
        .with_http()
        .with_endpoint(endpoint)
        .with_headers(headers)
        .build()
        .map_err(|e| TelemetryError::Otlp(e.to_string()))?;
    let provider = SdkLoggerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource(service))
        .build();
    let layer = OpenTelemetryTracingBridge::new(&provider)
        .with_filter(filter)
        .boxed();
    Ok((layer, provider))
}

fn target(cfg: &OtlpConfig, signal: &str) -> (String, std::collections::HashMap<String, String>) {
    let endpoint = format!("{}/v1/{signal}", cfg.endpoint.trim_end_matches('/'));
    let headers = cfg
        .headers
        .as_ref()
        .map(|h| h.expose().clone())
        .unwrap_or_default();
    (endpoint, headers)
}

fn resource(service: &'static str) -> Resource {
    Resource::builder()
        .with_attributes([KeyValue::new("service.name", service)])
        .build()
}
