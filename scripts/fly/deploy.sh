#!/usr/bin/env sh
# Deploys the three fly apps from the repository root:
#   <prefix>-user  private (Flycast), always on, REST :80 + gRPC :50051
#   <prefix>-board private (Flycast), stops when idle
#   <prefix>-edge  public, gateway + auth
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
  grep -v '=$' | fly secrets import --stage -a "$1"
}

telemetry_secrets() {
  if [ -n "${OPENSEARCH_URL:-}" ]; then
    echo "APP__TELEMETRY__LOG__OPENSEARCH__URL=$OPENSEARCH_URL"
    echo "APP__TELEMETRY__LOG__OPENSEARCH__RETENTION_DAYS=3"
  else
    echo "APP__TELEMETRY__LOG__SINK=stdout"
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
  {
    echo "APP__DATABASE__URL=$USER_DATABASE_URL"
    echo "APP__EVENTS__REDIS__URL=$REDIS_URL"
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
    telemetry_secrets
  } | stage_secrets "$app"
  deploy board --no-public-ips --flycast
fi

if [ "$only" = all ] || [ "$only" = edge ]; then
  app="$prefix-edge"
  ensure_app "$app"
  eval "$("$root/scripts/gen-jwt-keys.sh" "$root/.keys")"
  {
    # printf, not echo: some sh builtins expand the literal \n in the PEM values.
    printf '%s\n' "APP__AUTH__JWT__PRIVATE_KEY_PEM=$APP__AUTH__JWT__PRIVATE_KEY_PEM"
    printf '%s\n' "APP__GATEWAY__JWT__PUBLIC_KEY_PEM=$APP__GATEWAY__JWT__PUBLIC_KEY_PEM"
    echo "APP__GATEWAY__UPSTREAMS__USER=http://$prefix-user.flycast"
    echo "APP__GATEWAY__UPSTREAMS__BOARD=http://$prefix-board.flycast"
    echo "APP__AUTH__USER_GRPC_URL=http://$prefix-user.flycast:50051"
    telemetry_secrets
  } | stage_secrets "$app"
  deploy edge
  echo "edge: https://$app.fly.dev"
fi
