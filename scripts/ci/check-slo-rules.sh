#!/usr/bin/env bash
# Renders the chart's SLO PrometheusRule and checks it with promtool, then runs its unit tests (slo-rules-test.yaml).
set -euo pipefail
cd "$(dirname "$0")/../.."
PROMETHEUS=prom/prometheus:v3.17.0@sha256:a6f2ddb4d32d78318cb4b13444db5bc15121785be19b74599ae1067a9a20761c
dir=$(mktemp -d); trap 'rm -rf "$dir"' EXIT
helm template blueprint deploy/helm/blueprint --set monitoring.prometheusRule.enabled=true \
  --show-only templates/prometheusrule.yaml | sed -n '/^spec:$/,$p' | sed '1d; s/^  //' > "$dir/slo-rules.yaml"
cp scripts/ci/slo-rules-test.yaml "$dir/"
docker run --rm --user "$(id -u):$(id -g)" -v "$dir":/rules -w /rules --entrypoint promtool "$PROMETHEUS" check rules slo-rules.yaml
docker run --rm --user "$(id -u):$(id -g)" -v "$dir":/rules -w /rules --entrypoint promtool "$PROMETHEUS" test rules slo-rules-test.yaml
