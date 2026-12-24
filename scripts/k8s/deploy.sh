#!/usr/bin/env sh
# Builds the images, pushes them to the minikube registry addon, creates
# Secrets and migration ConfigMaps, then installs the Helm chart.
#
# Needs: minikube started with a NetworkPolicy-enforcing CNI
# (`minikube start --cni=calico`, addon: registry), Envoy Gateway with the
# GatewayClass `eg` (docs/deploy-k8s.md), kubectl, helm, docker, and the
# registry reachable on localhost:5000 from the Docker daemon (docs/runbook.md 4-1).
#
#   scripts/k8s/deploy.sh [tag]     # default tag: current git commit
set -eu

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
[ -f .env.k8s ] || { echo ".env.k8s not found: cat .env.prod.sample deploy/minikube/env.sample > .env.k8s, and fill it in" >&2; exit 1; }
. scripts/lib/env-list.sh
check_env_file .env.k8s minikube
set -a; . ./.env.k8s; set +a

tag=${1:-$(git rev-parse --short HEAD)}
# Event broker: rabbitmq (AMQP_URL) or redis (REDIS_URL, Redis Streams).
provider=${EVENTS_PROVIDER:-rabbitmq}
case $provider in
  rabbitmq) [ -n "${AMQP_URL:-}" ] || { echo "AMQP_URL is required with EVENTS_PROVIDER=rabbitmq" >&2; exit 1; } ;;
  redis) ;;
  *) echo "EVENTS_PROVIDER must be rabbitmq or redis" >&2; exit 1 ;;
esac
registry=${REGISTRY:-localhost:5000}
ns=${NAMESPACE:-blueprint}

kubectl get gatewayclass eg >/dev/null 2>&1 || {
  echo "GatewayClass 'eg' not found: install Envoy Gateway first (docs/deploy-k8s.md)" >&2
  exit 1
}

# --- images ----------------------------------------------------------------
REGISTRY="$registry" "$root/scripts/ci/build-images.sh" "$tag"

# --- secrets and migrations ------------------------------------------------
kubectl create namespace "$ns" --dry-run=client -o yaml | kubectl apply -f -
# Pod Security Admission: reject pods that break the "restricted" profile.
kubectl label namespace "$ns" --overwrite \
  pod-security.kubernetes.io/enforce=restricted \
  pod-security.kubernetes.io/enforce-version=latest \
  pod-security.kubernetes.io/warn=restricted \
  pod-security.kubernetes.io/audit=restricted

# Port of a URL like scheme://user:pass@host:port/path, or $2 when absent.
url_port() {
  hp=${1#*://}; hp=${hp#*@}; hp=${hp%%/*}; hp=${hp%%\?*}
  case $hp in
    *\]:*|[!\[]*:*) echo "${hp##*:}" ;;
    *) echo "$2" ;;
  esac
}

# Prints FLYWAY_URL/USER/PASSWORD for a postgres:// URL.
flyway_env() {
  rest=${1#*://}; creds=${rest%%@*}
  echo "FLYWAY_URL=jdbc:postgresql://${rest#*@}"
  echo "FLYWAY_USER=${creds%%:*}"
  echo "FLYWAY_PASSWORD=${creds#*:}"
}

# Logs go to stdout for the node collector (docs/observability.md). Direct
# OpenSearch shipping stays available as an opt-in.
telemetry_env() {
  if [ -n "${OPENSEARCH_URL:-}" ]; then
    echo "APP__TELEMETRY__LOG__SINK=stdout,opensearch"
    echo "APP__TELEMETRY__LOG__OPENSEARCH__URL=$OPENSEARCH_URL"
  fi
  echo "APP__TELEMETRY__OTLP__ENDPOINT=${OTLP_ENDPOINT:-}"
  echo "APP__TELEMETRY__OTLP__HEADERS__AUTHORIZATION=${OTLP_AUTHORIZATION:-}"
  echo "APP__TELEMETRY__SENTRY__DSN=${SENTRY_DSN:-}"
}

# Reads KEY=VALUE lines on stdin (empty values dropped) into Secret $1.
apply_secret() {
  file=$(mktemp)
  grep -v '^[^=]*=$' > "$file" || true
  kubectl -n "$ns" create secret generic "$1" --from-env-file="$file" \
    --dry-run=client -o yaml | kubectl apply -f -
  rm -f "$file"
}

# The JWT key comes from .env.k8s when it has one, else is made once in .keys/.
[ -n "${APP__AUTH__JWT__PRIVATE_KEY_PEM:-}" ] ||
  eval "$("$root/scripts/gen-jwt-keys.sh" "$root/.keys")"

{
  echo "APP__DATABASE__URL=$USER_DATABASE_URL"
  echo "APP__EVENTS__PROVIDER=$provider"
  echo "APP__EVENTS__AMQP__URL=${AMQP_URL:-}"
  echo "APP__EVENTS__REDIS__URL=$REDIS_URL"
  printf '%s\n' "APP__AUTH__JWT__PRIVATE_KEY_PEM=$APP__AUTH__JWT__PRIVATE_KEY_PEM"
  pass_env user
  user_storage_env
  flyway_env "$USER_DATABASE_URL"
  telemetry_env
} | apply_secret user-secrets
{
  echo "APP__DATABASE__URL=$BOARD_DATABASE_URL"
  echo "APP__EVENTS__PROVIDER=$provider"
  echo "APP__EVENTS__AMQP__URL=${AMQP_URL:-}"
  # Revoked members are looked up in Redis with either broker.
  echo "APP__EVENTS__REDIS__URL=$REDIS_URL"
  pass_env board
  flyway_env "$BOARD_DATABASE_URL"
  telemetry_env
} | apply_secret board-secrets

services=$(scripts/services.sh)
for svc in $services; do
  [ -d "migrations/$svc/postgresql" ] || continue
  kubectl -n "$ns" create configmap "$svc-migrations" \
    --from-file="migrations/$svc/postgresql" --dry-run=client -o yaml | kubectl apply -f -
done

# --- release ---------------------------------------------------------------
# NetworkPolicy egress: the DB, Redis and AMQP ports (Redis Cloud uses a
# per-database port; amqps defaults to 5671), the search engine's port, plus
# 443 for OTLP, OpenSearch and Sentry.
egress_ports="443,$(url_port "$USER_DATABASE_URL" 5432),$(url_port "$BOARD_DATABASE_URL" 5432),$(url_port "$REDIS_URL" 6379)"
case ${AMQP_URL:-} in
  amqps://*) egress_ports="$egress_ports,$(url_port "$AMQP_URL" 5671)" ;;
  amqp://*) egress_ports="$egress_ports,$(url_port "$AMQP_URL" 5672)" ;;
esac
# A hosted search engine listens on its own port (Aiven: per service).
case ${APP__SEARCH__URL:-} in
  https://*) egress_ports="$egress_ports,$(url_port "$APP__SEARCH__URL" 443)" ;;
  http://*) egress_ports="$egress_ports,$(url_port "$APP__SEARCH__URL" 80)" ;;
esac

# The edge secret goes in on stdin, so it stays out of the process list.
printf 'gateway: { trustedClient: { secret: "%s" } }\n' "${EDGE_CLIENT_SECRET:-}" |
  helm upgrade --install blueprint deploy/helm/blueprint -n "$ns" \
    --set image.registry="$registry" --set-string image.tag="$tag" \
    --set "networkPolicy.externalEgressPorts={$egress_ports}" \
    -f - \
    --wait --timeout 5m

echo "Run 'minikube tunnel', map 127.0.0.1 to blueprint.local in /etc/hosts, then: curl http://blueprint.local/api/v1/posts"
