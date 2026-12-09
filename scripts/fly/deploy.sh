#!/usr/bin/env sh
# Deploys the three fly apps from the repository root:
#   <prefix>-user  private (Flycast), always on, REST :80 + gRPC :50051,
#                  sign-in and the JWKS
#   <prefix>-board private (Flycast), stops when idle, asks user over gRPC
#   <prefix>-edge  public, Envoy: routing, JWT check, CORS
#
# Needs: flyctl logged in (`fly auth login`) and .env.fly (see .env.fly.sample).
# Images are built on fly's remote builder, so local Docker is not required.
#
#   scripts/fly/deploy.sh            # migrate, set secrets, deploy all
#   scripts/fly/deploy.sh user       # one app only (user | board | edge)
set -eu

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
[ -f .env.fly ] || { echo ".env.fly not found; copy .env.fly.sample" >&2; exit 1; }
set -a; . ./.env.fly; set +a

prefix=${FLY_APP_PREFIX:-mbr}
org=${FLY_ORG:-personal}
only=${1:-all}

ensure_app() {
  fly status -a "$1" >/dev/null 2>&1 || fly apps create "$1" --org "$org"
}

# Reads KEY=VALUE lines on stdin and stages them as secrets of app $1, so they
# apply on the next deploy instead of restarting machines now. Lines with an
# empty value are skipped.
stage_secrets() {
  grep -v '^[^=]*=$' | fly secrets import --stage -a "$1"
}

# APP__AUTH__OAUTH__* from .env.fly, passed to user unchanged.
oauth_settings() {
  env | grep '^APP__AUTH__OAUTH__' || true
}

# Log sinks: stdout always (`fly logs`), otlp when Grafana Cloud is set,
# opensearch when OpenSearch is set.
log_sinks() {
  sinks=stdout
  [ -n "${OTLP_ENDPOINT:-}" ] && sinks="$sinks,otlp"
  [ -n "${OPENSEARCH_URL:-}" ] && sinks="$sinks,opensearch"
  echo "$sinks"
}

telemetry_secrets() {
  echo "APP__TELEMETRY__LOG__SINK=$(log_sinks)"
  if [ -n "${OPENSEARCH_URL:-}" ]; then
    echo "APP__TELEMETRY__LOG__OPENSEARCH__URL=$OPENSEARCH_URL"
    echo "APP__TELEMETRY__LOG__OPENSEARCH__RETENTION_DAYS=3"
  fi
  echo "APP__TELEMETRY__OTLP__ENDPOINT=${OTLP_ENDPOINT:-}"
  echo "APP__TELEMETRY__OTLP__HEADERS__AUTHORIZATION=${OTLP_AUTHORIZATION:-}"
  echo "APP__TELEMETRY__SENTRY__DSN=${SENTRY_DSN:-}"
}

deploy() {
  name=$1; shift
  fly deploy . -c "deploy/fly/$name.toml" -a "$prefix-$name" \
    --dockerfile deploy/docker/Dockerfile --ha=false "$@"
}

if [ "$only" = all ] || [ "$only" = user ]; then
  app="$prefix-user"
  ensure_app "$app"
  "$root/scripts/db/migrate.sh" user "$USER_DATABASE_URL"
  eval "$("$root/scripts/gen-jwt-keys.sh" "$root/.keys")"
  {
    echo "APP__DATABASE__URL=$USER_DATABASE_URL"
    echo "APP__EVENTS__REDIS__URL=$REDIS_URL"
    # printf, not echo: some sh builtins expand the literal \n in the PEM value.
    printf '%s\n' "APP__AUTH__JWT__PRIVATE_KEY_PEM=$APP__AUTH__JWT__PRIVATE_KEY_PEM"
    oauth_settings
    telemetry_secrets
  } | stage_secrets "$app"
  deploy user --no-public-ips --flycast
fi

if [ "$only" = all ] || [ "$only" = board ]; then
  app="$prefix-board"
  ensure_app "$app"
  "$root/scripts/db/migrate.sh" board "$BOARD_DATABASE_URL"
  {
    echo "APP__DATABASE__URL=$BOARD_DATABASE_URL"
    echo "APP__EVENTS__REDIS__URL=$REDIS_URL"
    echo "APP__MEMBERS__USER_GRPC_URL=http://$prefix-user.flycast:50051"
    telemetry_secrets
  } | stage_secrets "$app"
  deploy board --no-public-ips --flycast
fi

if [ "$only" = all ] || [ "$only" = edge ]; then
  app="$prefix-edge"
  ensure_app "$app"
  # Envoy reads no environment: the config is rendered here and baked into
  # the image. Upstreams are the Flycast addresses (Fly Proxy wakes board).
  build=$(mktemp -d)
  cp deploy/envoy/Dockerfile "$build/"
  ENVOY_USER_HOST="$prefix-user.flycast" ENVOY_USER_PORT=80 \
  ENVOY_BOARD_HOST="$prefix-board.flycast" ENVOY_BOARD_PORT=80 \
  ENVOY_XFF_TRUSTED_HOPS=1 ENVOY_CORS_ORIGINS="${CORS_ALLOWED_ORIGINS:-}" \
    "$root/scripts/envoy/render.sh" > "$build/envoy.yaml"
  fly deploy "$build" -c "$root/deploy/fly/edge.toml" -a "$app" \
    --dockerfile "$build/Dockerfile" --ha=false
  rm -rf "$build"
  echo "edge: https://$app.fly.dev"
fi
