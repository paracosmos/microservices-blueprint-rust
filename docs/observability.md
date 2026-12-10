# Observability: logs, traces, error tracking

Every backend is an adapter chosen by configuration, so moving from free SaaS to enterprise or AWS needs no code change. The implementation is in `crates/core/src/telemetry/`.

| Concern | Config key | Adapters | Free default | Enterprise/AWS |
| --- | --- | --- | --- | --- |
| Logs | `telemetry.log.sink` | `stdout`, `otlp`, `opensearch` (alias `elasticsearch`). Several, comma-separated | Grafana Cloud Logs (Loki, OTLP) | OpenTelemetry Collector, Amazon OpenSearch Service, CloudWatch |
| Traces | `telemetry.otlp` | OTLP/HTTP | Grafana Cloud Traces (Tempo) | OpenTelemetry Collector, AWS Distro for OpenTelemetry |
| Errors | `telemetry.sentry` | Sentry protocol | sentry.io free | Sentry paid, self-hosted |

Credentials (the OTLP auth header, the OpenSearch URL, the Sentry DSN) come only from environment variables. They are listed in `.env.sample`.

## Logs

### Choosing sinks

`telemetry.log.sink` takes a comma-separated string or a list and sends to several places at once. The default is `stdout`. The old value `both` means `stdout,opensearch`.

| Value | Sends to | Required settings |
| --- | --- | --- |
| `stdout` | One JSON line on standard output | None |
| `otlp` | OTLP/HTTP `/v1/logs` (Grafana Cloud Loki and others) | `telemetry.otlp.endpoint` |
| `opensearch` | OpenSearch/Elasticsearch `_bulk` | `telemetry.log.opensearch.url` |

If an enabled sink lacks its settings, startup fails.

### Linking traces and logs

Logs written inside a span carry that span's `trace_id` and `span_id`. In Grafana, a trace links straight to the logs with the same `trace_id`.

- The HTTP request span takes the incoming W3C `traceparent` as its parent and also writes `trace_id` and `span_id` as stdout JSON fields[^w3c].
- For board -> user gRPC calls, the caller puts `traceparent` in the metadata and user's gRPC server takes it as the parent, so board's and user's spans form one trace.
- Envoy passes `traceparent` through. It does not export spans of its own.
- Logs from the transport libraries (hyper, reqwest, h2, rustls, opentelemetry) are not sent to OTLP or OpenSearch, so that shipping logs does not create more logs in a loop.

### Best practice: stdout + a platform collector

The app writes one JSON line per event to stdout and the platform decides where it goes. The app does not need the log backend's address, and a slow backend does not affect request handling ([The Twelve-Factor App: Logs](https://12factor.net/logs), [Kubernetes Logging Architecture](https://kubernetes.io/docs/concepts/cluster-administration/logging/)).

- Local K8s (minikube): run Grafana Alloy, Fluent Bit or the OpenTelemetry Collector as a DaemonSet that reads the node's container logs and ships them. Left as an exercise (below). The chart default is `stdout`.
- AWS: Fluent Bit or the ADOT Collector on EKS, the awslogs driver on ECS.

### fly.io: Alloy sidecar (default)

fly has no shared place like a K8s node, so a DaemonSet is not possible. Instead this uses the sidecar form of OpenTelemetry's agent pattern[^otelagent]. Each user and board machine also runs a Grafana Alloy container (fly multi-container Machines[^flymc]), and the service sends OTLP to `127.0.0.1:4318`. Alloy batches, retries and forwards to Grafana Cloud.

- The switch is `FLY_TELEMETRY` in `.env.fly`. `sidecar` (default) runs two containers; `direct` has no sidecar and the service sends straight to Grafana Cloud (the No Collector pattern, for development and small setups[^otelnocol]). With `OTLP_ENDPOINT` empty, both are off.
- Only the Alloy container gets the Grafana credentials (`GRAFANA_OTLP_ENDPOINT`, `GRAFANA_OTLP_AUTH`). On a multi-container Machine, a fly secret reaches only the containers that name it, so the deploy script builds a secret list per container.
- When a machine starts, Alloy takes about 95 seconds before it accepts OTLP. Traces and logs the service sends meanwhile are dropped (stdout logs stay in `fly logs`). A container health check to delay the service was tried, but with a health check the machine hangs at "configuring containers", so it is not used (2026-12-09, flyctl 0.5.27). This is a trade-off.
- Config: `deploy/fly/alloy/config.alloy`. The deploy script attaches it with `[experimental] machine_config`.
- fly documents multi-container Machines as experimental. Going from the sidecar back to `direct`, `fly deploy` alone does not remove the container. See runbook 5-6.

Measured on fly (2026-12-09, 256MB machines with about 210MB usable, after two E2E runs): user had Alloy RSS 71MB and 88MB memory left, board 82MB and 106MB, no OOM. Alloy sent as many spans and logs as it received, with 0 export failures.

### Optional: OpenSearch (Bonsai)

Turn on the `opensearch` sink when you need full-text search or want to practise for AWS OpenSearch Service.

Adapter behaviour:

- Logs go into an in-memory channel (10,000 lines by default) and the call returns at once. When the channel is full, new lines are dropped and the count goes to stderr. Logging never blocks a request.
- A background task sends `_bulk` every 500 lines or 2 seconds. 5xx, 429 and network errors are retried up to 3 times.
- On a shutdown signal it sends the remaining logs, then exits (5 seconds at most).
- Indices are per service and per UTC day: `logs-<service>-YYYY.MM.DD`. Each document has a `service` field.

Three-day retention: indices are split by day, so old indices are deleted whole.

1. The best practice is to let the cluster delete them: ISM policies on OpenSearch, ILM on Elasticsearch.
2. Whether the free plan allows ISM was not confirmed. So the app also deletes its own service's expired indices at startup and once a day (`retention_days`, default 3, today included). If the cluster has an ISM policy, turn this off with `retention_days: 0`.

Example OpenSearch ISM policy (run in Dev Tools):

```json
PUT _plugins/_ism/policies/logs-3d
{
  "policy": {
    "description": "Delete log indices after 3 days",
    "default_state": "hot",
    "states": [
      { "name": "hot", "actions": [], "transitions": [ { "state_name": "delete", "conditions": { "min_index_age": "3d" } } ] },
      { "name": "delete", "actions": [ { "delete": {} } ], "transitions": [] }
    ],
    "ism_template": { "index_patterns": ["logs-*"], "priority": 100 }
  }
}
```

Bonsai gives the cluster URL as `https://<user>:<password>@<host>`. Put it as is in `APP__TELEMETRY__LOG__OPENSEARCH__URL`. The adapter strips the credentials from the URL and sends them as an Authorization header, so the password never appears in logs. The free plan's shard and document limits were not confirmed.

### Exercise: switch to a collector on minikube

1. Leave the services' `telemetry.log.sink` at `stdout` (the default).
2. Install Grafana Alloy or Fluent Bit as a DaemonSet that reads `/var/log/containers/*.log` and ships to Grafana Cloud (or OpenSearch).
3. Compare direct shipping from the app with a collector: loss on app restart, impact of a backend outage, where the config lives.

## Traces (OTLP)

On when `telemetry.otlp.endpoint` is set. The path `/v1/traces` (`/v1/logs` for logs) is appended automatically. A W3C `traceparent` propagator is registered, so edge (Envoy) -> board -> user (gRPC) calls form one trace (see "Linking traces and logs" above).

Grafana Cloud: traces and logs share the endpoint and header. Get the endpoint, instance ID and token from the stack's OpenTelemetry page. The header is `Basic base64(<instance-id>:<token>)`.

```sh
APP__TELEMETRY__OTLP__ENDPOINT=https://otlp-gateway-<region>.grafana.net/otlp
APP__TELEMETRY__OTLP__HEADERS__AUTHORIZATION="Basic <base64>"
```

## Metrics (Prometheus)

Each service serves `GET /metrics` on its HTTP port in the Prometheus text format, the counterpart of the Kotlin services' `/actuator/prometheus`. HTTP requests are the histogram `http_server_requests_seconds` with Micrometer's labels `method`, `uri` (the route template, such as `/api/v1/posts/{id}`, or `NOT_FOUND`, `REDIRECTION`, `UNKNOWN` for unmatched requests), `status` and `outcome`. The `_count` and `_sum` series match the Kotlin services; the Kotlin side has `_max` but no buckets, so percentile panels work only here. Scrapes of `/metrics` are not recorded.

Nothing scrapes `/metrics` yet: the edge does not route it, and no Prometheus or Alloy scrape job is configured. Scrape it from inside the cluster or the fly private network; with `networkPolicy.enabled`, add an ingress rule for the scraper's namespace first.

```sh
curl -s localhost:8083/metrics | grep http_server_requests_seconds_count
```

## Error tracking (Sentry)

On when `telemetry.sentry.dsn` is set. Error-level events become Sentry issues, and info and above go along as breadcrumbs. Panics are reported too.

```sh
APP__TELEMETRY__SENTRY__DSN=https://<key>@<org>.ingest.sentry.io/<project>
APP__TELEMETRY__SENTRY__ENVIRONMENT=fly
```

[^w3c]: W3C Trace Context: https://www.w3.org/TR/trace-context/
[^otelagent]: OpenTelemetry, Agent deployment pattern: https://opentelemetry.io/docs/collector/deploy/agent/
[^otelnocol]: OpenTelemetry, No Collector: https://opentelemetry.io/docs/collector/deploy/other/no-collector/
[^flymc]: fly.io, Multi-container Machines: https://docs.fly.io/machines/guides-examples/multi-container-machines
