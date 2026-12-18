# Observability: logs, traces, metrics, SLOs, error tracking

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
- Envoy passes `traceparent` through. It does not export spans of its own.
- Logs from the transport libraries (hyper, reqwest, h2, rustls, opentelemetry) are not sent to OTLP or OpenSearch, so that shipping logs does not create more logs in a loop.

### Best practice: stdout + a platform collector

The app writes one JSON line per event to stdout and the platform decides where it goes. The app does not need the log backend's address, and a slow backend does not affect request handling ([The Twelve-Factor App: Logs](https://12factor.net/logs), [Kubernetes Logging Architecture](https://kubernetes.io/docs/concepts/cluster-administration/logging/)).

- Local K8s (minikube): run Grafana Alloy, Fluent Bit or the OpenTelemetry Collector as a DaemonSet that reads the node's container logs and ships them. Left as an exercise (below). The chart default is `stdout`.
- AWS: Fluent Bit or the ADOT Collector on EKS, the awslogs driver on ECS.

### fly.io: Alloy sidecar (default)

fly has no shared place like a K8s node, so a DaemonSet is not possible. Instead this uses the sidecar form of OpenTelemetry's agent pattern[^otelagent]. Each user and board machine also runs a Grafana Alloy container (fly multi-container Machines[^flymc]), and the service sends OTLP to `127.0.0.1:4318`. Alloy batches, retries and forwards to Grafana Cloud.

- The switch is `FLY_TELEMETRY` in `.env.prod`. `sidecar` (default) runs two containers; `direct` has no sidecar and the service sends straight to Grafana Cloud (the No Collector pattern, for development and small setups[^otelnocol]). With `OTLP_ENDPOINT` empty, both are off.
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

The OpenTelemetry Rust SDK is Stable for metrics and logs but Beta for traces[^otelrust]: the tracing API may still change between releases.

On when `telemetry.otlp.endpoint` is set. The path `/v1/traces` (`/v1/logs` for logs) is appended automatically. A W3C `traceparent` propagator is registered, so edge (Envoy) -> service calls form one trace (see "Linking traces and logs" above).

Grafana Cloud: traces and logs share the endpoint and header. Get the endpoint, instance ID and token from the stack's OpenTelemetry page. The header is `Basic base64(<instance-id>:<token>)`.

```sh
APP__TELEMETRY__OTLP__ENDPOINT=https://otlp-gateway-<region>.grafana.net/otlp
APP__TELEMETRY__OTLP__HEADERS__AUTHORIZATION="Basic <base64>"
```

## Metrics (Prometheus)

Each service serves `GET /metrics` on its HTTP port in the Prometheus text format, the counterpart of the Kotlin services' `/actuator/prometheus`. HTTP requests are the histogram `http_server_requests_seconds` with Micrometer's labels `method`, `uri` (the route template, such as `/api/v1/posts/{id}`, or `NOT_FOUND`, `REDIRECTION`, `UNKNOWN` for unmatched requests), `status` and `outcome`. The `_count` and `_sum` series match the Kotlin services; the Kotlin side has `_max` but no buckets, so percentile panels work only here. Scrapes of `/metrics` are not recorded.

board also counts likes refused because their post row stayed locked, `board_like_lock_timeouts_total` (docs/runbook.md 3-5n).

Nothing scrapes `/metrics` yet: the edge does not route it, and no Prometheus or Alloy scrape job is configured. Scrape it from inside the cluster or the fly private network; with `networkPolicy.enabled`, add an ingress rule for the scraper's namespace first.

```sh
curl -s localhost:8083/metrics | grep http_server_requests_seconds_count
```

## Service level objectives

Two SLIs, measured where the client meets the system: the edge. The targets suit two 1 GB nodes that each go down while they deploy (`strategy: Recreate`), not a paid service.

| SLI | Good event | SLO (30 days) | Error budget |
| --- | --- | --- | --- |
| Availability | A response that is not 5xx | 99.5% | 0.5% of responses, about 3.6 hours of full outage |
| Latency | A response within 500 ms | 95% | 5% of responses slower than 500 ms |

An SLI is a measured ratio of good events to all events and an SLO the target for it[^sloch]. Alerts fire on the error budget's burn rate, not on single errors, with a long window to be sure and a short one to stop paging once it recovers[^alerting]:

| Alert | Burn rate | Long window | Short window | Ratio of bad responses | Budget used when it fires |
| --- | --- | --- | --- | --- | --- |
| Fast (page) | 14.4 | 1 h | 5 min | > 7.2% | 2% |
| Slow (ticket) | 6 | 6 h | 30 min | > 3% | 5% |

The ratio is the burn rate times the budget (14.4 x 0.5% = 7.2%). With little traffic a single error is a large ratio, so the OCI alarms below also need a minimum number of errors[^lowtraffic].

### On the Micro nodes: OCI Monitoring alarms

Nothing scrapes `/metrics` there, so the alarms use what the Oracle load balancer already reports (`oci_lbaas`, one point a minute): `HttpResponses5xx` and `HttpResponses` of the HTTPS listener count what clients received from both nodes, `ResponseTimeHttpHeader` of the backend set `rust` is the nodes' **average** response time, and `UnHealthyBackendServers` counts nodes that fail the health check. `scripts/micro/alarms.sh` creates or updates the alarms and a Notifications topic; Monitoring and Notifications (1,000 mails a month) are in Oracle's Always Free resources.

| Alarm | Severity | Fires when |
| --- | --- | --- |
| `mbr-availability-fast` | Critical | 5xx ratio over 1 h > 7.2% and at least 5 errors |
| `mbr-availability-slow` | Warning | 5xx ratio over 6 h > 3% and at least 10 errors |
| `mbr-latency` | Warning | Average response time over 15 min > 1000 ms for 10 min |
| `mbr-no-backend` | Critical | Both nodes fail the health check for 3 min, which little traffic may not turn into enough errors |

```sh
ALERT_EMAIL=<address> COMPARTMENT_ID=<tenancy or compartment> LB_ID=<load balancer> OCI_CLI_REGION=<region> scripts/micro/alarms.sh
```

`ALERT_EMAIL` adds a mail subscription to the topic; it starts only after its owner confirms the mail Oracle sends. Run it again after changing a threshold. A node that is being deployed may count as unhealthy; the alarm needs both.

**Compromises**: an OCI alarm has one window, so the short window is replaced by the minimum error count. The load balancer reports no percentile, so the latency alarm watches the average, which hides a slow tail: the 95% within 500 ms objective is measured only where the histogram below is scraped.

### On Kubernetes with Prometheus: PrometheusRule

With the Prometheus Operator in the cluster, `monitoring.prometheusRule.enabled: true` adds a `PrometheusRule` with the burn-rate alerts for both SLOs, without the minimum error count, on the services' `http_server_requests_seconds` histogram: per scrape `job`, `/api/` routes only, both windows, the `le="0.5"` bucket for latency (`objectives.latency.seconds` must be one of the bucket bounds in `crates/core/src/metrics.rs`, written as the exporter writes it). Set `monitoring.prometheusRule.labels` to what the Prometheus `ruleSelector` expects. It also raises the ticket `BlueprintLikeLockTimeouts` when likes keep finding their post row locked (docs/runbook.md 3-5n). `scripts/ci/check-slo-rules.sh` checks the rendered rules with promtool and runs their unit tests. It counts what the services answer, so it misses errors of the edge itself, such as a 503 while a service has no pod. The chart does not make the cluster scrape `/metrics`: add a `ServiceMonitor` or a scrape job, and an ingress rule for the scraper when `networkPolicy.enabled`. Without the operator's CRDs, enabling it makes the install fail.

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
[^otelrust]: OpenTelemetry, Rust: https://opentelemetry.io/docs/languages/rust/
[^sloch]: Google SRE book, Service Level Objectives: https://sre.google/sre-book/service-level-objectives/
[^alerting]: Google SRE workbook, Alerting on SLOs (multiwindow, multi-burn-rate alerts): https://sre.google/workbook/alerting-on-slos/
[^lowtraffic]: Google SRE workbook, Alerting on SLOs, Low-traffic services and error budget alerting: https://sre.google/workbook/alerting-on-slos/
