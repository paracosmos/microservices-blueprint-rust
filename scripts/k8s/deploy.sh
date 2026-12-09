#!/usr/bin/env sh
# Builds the images, pushes them to the minikube registry addon, creates
# Secrets and migration ConfigMaps, then installs the Helm chart.
#
# Needs: minikube (addons: registry, ingress), kubectl, helm, docker, and the
# registry reachable on localhost:5000, for example:
#   kubectl port-forward -n kube-system svc/registry 5000:80
#
#   scripts/k8s/deploy.sh [tag]     # default tag: current git commit
set -eu

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
[ -f .env.k8s ] || { echo ".env.k8s not found; copy .env.k8s.sample" >&2; exit 1; }
set -a; . ./.env.k8s; set +a

tag=${1:-$(git rev-parse --short HEAD)}
registry=${REGISTRY:-localhost:5000}
ns=${NAMESPACE:-blueprint}

# --- images ----------------------------------------------------------------
for pair in gateway:gateway:gateway auth:auth:auth user:user-app:user board:board-app:board; do
  name=${pair%%:*}; rest=${pair#*:}; package=${rest%%:*}; bin=${rest#*:}
  image="$registry/mbr-$name:$tag"
  docker build -f deploy/docker/Dockerfile \
    --build-arg PACKAGE="$package" --build-arg BIN="$bin" -t "$image" .
  docker push "$image"
done

# --- secrets and migrations ------------------------------------------------
kubectl create namespace "$ns" --dry-run=client -o yaml | kubectl apply -f -

# Prints FLYWAY_URL/USER/PASSWORD for a postgres:// URL.
flyway_env() {
  rest=${1#*://}; creds=${rest%%@*}
  echo "FLYWAY_URL=jdbc:postgresql://${rest#*@}"
  echo "FLYWAY_USER=${creds%%:*}"
  echo "FLYWAY_PASSWORD=${creds#*:}"
}

telemetry_env() {
  if [ -n "${OPENSEARCH_URL:-}" ]; then
    echo "APP__TELEMETRY__LOG__SINK=both"
    echo "APP__TELEMETRY__LOG__OPENSEARCH__URL=$OPENSEARCH_URL"
  fi
  echo "APP__TELEMETRY__OTLP__ENDPOINT=${OTLP_ENDPOINT:-}"
  echo "APP__TELEMETRY__OTLP__HEADERS__AUTHORIZATION=${OTLP_AUTHORIZATION:-}"
  echo "APP__TELEMETRY__SENTRY__DSN=${SENTRY_DSN:-}"
}

# Reads KEY=VALUE lines on stdin (empty values dropped) into Secret $1.
apply_secret() {
  file=$(mktemp)
  grep -v '=$' > "$file" || true
  kubectl -n "$ns" create secret generic "$1" --from-env-file="$file" \
    --dry-run=client -o yaml | kubectl apply -f -
  rm -f "$file"
}

eval "$("$root/scripts/gen-jwt-keys.sh" "$root/.keys")"

{
  echo "APP__GATEWAY__JWT__PUBLIC_KEY_PEM=$APP__GATEWAY__JWT__PUBLIC_KEY_PEM"
  telemetry_env
} | apply_secret gateway-secrets
{
  echo "APP__AUTH__JWT__PRIVATE_KEY_PEM=$APP__AUTH__JWT__PRIVATE_KEY_PEM"
  telemetry_env
} | apply_secret auth-secrets
{
  echo "APP__DATABASE__URL=$USER_DATABASE_URL"
  echo "APP__EVENTS__REDIS__URL=$REDIS_URL"
  flyway_env "$USER_DATABASE_URL"
  telemetry_env
} | apply_secret user-secrets
{
  echo "APP__DATABASE__URL=$BOARD_DATABASE_URL"
  echo "APP__EVENTS__REDIS__URL=$REDIS_URL"
  flyway_env "$BOARD_DATABASE_URL"
  telemetry_env
} | apply_secret board-secrets

for svc in user board; do
  kubectl -n "$ns" create configmap "$svc-migrations" \
    --from-file="migrations/$svc/postgresql" --dry-run=client -o yaml | kubectl apply -f -
done

# --- release ---------------------------------------------------------------
helm upgrade --install blueprint deploy/helm/blueprint -n "$ns" \
  --set image.registry="$registry" --set image.tag="$tag" --wait --timeout 5m

echo "Run 'minikube tunnel', map 127.0.0.1 to blueprint.local in /etc/hosts, then: curl http://blueprint.local/health/ready"
