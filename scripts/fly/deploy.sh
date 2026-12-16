#!/usr/bin/env sh
# Deploys the three fly apps from the repository root:
#   <prefix>-user  private (Flycast), always on: users, sign-in, the JWKS
#   <prefix>-board private (Flycast), stops when idle
#   <prefix>-edge  public, Envoy: routing, JWT check, CORS
#
# Needs: flyctl logged in (`fly auth login`) and .env.fly (see .env.fly.sample).
# Images are built on fly's remote builder, so local Docker is not required.
#
#   scripts/fly/deploy.sh            # migrate, set secrets, deploy all
#   scripts/fly/deploy.sh user       # one app only (user | board | edge)
#   TAG=<tag> SKIP_BUILD=1 scripts/fly/deploy.sh
#                                    # deploy images built earlier, as built
#
# SKIP_BUILD=1 pushes the local images registry.fly.io/<prefix>-{user,board}:<TAG>
# and deploys them with `fly deploy --image` (needs Docker). The fly workflow
# (.github/workflows/fly.yml) builds, tests and then runs it this way. The
# edge image is always built on fly's remote builder.
#
# Telemetry (FLY_TELEMETRY in .env.fly):
#   sidecar (default)  Grafana Alloy runs next to user and board in the same
#                      Machine (fly multi-container Machines, experimental);
#                      the service sends OTLP to 127.0.0.1:4318
#   direct             the service sends OTLP to Grafana Cloud itself
# Both need OTLP_ENDPOINT; without it there is no Alloy and no OTLP.
set -eu

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
[ -f .env.fly ] || { echo ".env.fly not found; copy .env.fly.sample" >&2; exit 1; }
set -a; . ./.env.fly; set +a

prefix=${FLY_APP_PREFIX:-mbr}
telemetry=${FLY_TELEMETRY:-sidecar}
ALLOY_VERSION=v1.22.0
[ -n "${OTLP_ENDPOINT:-}" ] || telemetry=none
case $telemetry in sidecar | direct | none) ;; *)
  echo "FLY_TELEMETRY must be sidecar or direct" >&2; exit 1 ;;
esac
org=${FLY_ORG:-personal}
# Event broker: rabbitmq (AMQP_URL, CloudAMQP) or redis (REDIS_URL, Redis Streams).
provider=${EVENTS_PROVIDER:-rabbitmq}
case $provider in
  rabbitmq) [ -n "${AMQP_URL:-}" ] || { echo "AMQP_URL is required with EVENTS_PROVIDER=rabbitmq" >&2; exit 1; } ;;
  redis) ;;
  *) echo "EVENTS_PROVIDER must be rabbitmq or redis" >&2; exit 1 ;;
esac
only=${1:-all}
registry=registry.fly.io
tag=
if [ -n "${TAG:-}" ] && [ "${SKIP_BUILD:-}" != 1 ]; then
  echo "TAG is used only with SKIP_BUILD=1" >&2; exit 1
fi
if [ "${SKIP_BUILD:-}" = 1 ]; then
  tag=${TAG:?SKIP_BUILD=1 needs TAG, the tag of the images to deploy}
  fly auth docker >/dev/null
fi

secrets_file=$(mktemp)
build=
trap 'rm -f "$secrets_file"; [ -z "$build" ] || rm -rf "$build"' EXIT

ensure_app() {
  fly status -a "$1" >/dev/null 2>&1 || fly apps create "$1" --org "$org"
}

# Reads KEY=VALUE lines on stdin and stages them as secrets of app $1, so they
# apply on the next deploy instead of restarting machines now. Lines with an
# empty value are skipped.
# The names staged last are kept in $secret_names for the sidecar config, so
# call it with a redirect, not at the end of a pipe (a subshell).
stage_secrets() {
  lines=$(grep -v '^[^=]*=$')
  secret_names=$(printf '%s\n' "$lines" | cut -d= -f1 | grep -v '^GRAFANA_' || true)
  printf '%s\n' "$lines" | fly secrets import --stage -a "$1"
}

# The broker settings of user and board.
events_secrets() {
  echo "APP__EVENTS__PROVIDER=$provider"
  echo "APP__EVENTS__AMQP__URL=${AMQP_URL:-}"
}

# APP__AUTH__OAUTH__*, APP__AUTH__MFA__* and APP__ADMIN__* from .env.fly, passed to user unchanged.
oauth_settings() {
  env | grep -E '^APP__(AUTH__(OAUTH|MFA)|ADMIN)__' || true
}

# Mail (Resend or Gmail SMTP), web push, recovery codes and notice links, passed to user
# unchanged. The SES keys go along for the Kotlin twin's sake; nothing here
# reads them yet.
notice_settings() {
  env | grep -E '^(APP__(MAIL|RECOVERY|NOTIFICATION|PUSH)__|RESEND_API_KEY=|GMAIL_[A-Z_]+=|SES_FROM=|AWS_SES_[A-Z_]+=|VAPID_[A-Z_]+=)' || true
}

# APP__STORAGE__* (file uploads) and APP__SEARCH__* (post search) from
# .env.fly, passed to board unchanged.
storage_settings() {
  env | grep -E '^APP__(STORAGE|SEARCH)__' || true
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
  case $telemetry in
    direct)
      echo "APP__TELEMETRY__OTLP__ENDPOINT=$OTLP_ENDPOINT"
      echo "APP__TELEMETRY__OTLP__HEADERS__AUTHORIZATION=${OTLP_AUTHORIZATION:-}"
      ;;
    sidecar)
      # Read by the Alloy container only (see sidecar_config).
      echo "GRAFANA_OTLP_ENDPOINT=$OTLP_ENDPOINT"
      echo "GRAFANA_OTLP_AUTH=${OTLP_AUTHORIZATION:-}"
      ;;
  esac
  echo "APP__TELEMETRY__SENTRY__DSN=${SENTRY_DSN:-}"
}

# JSON list of {env_var, name} for the given secret names.
secret_refs() {
  sep=
  for n in "$@"; do
    printf '%s{"env_var":"%s","name":"%s"}' "$sep" "$n" "$n"
    sep=,
  done
}

# Multi-container Machine config: the service ("app", whose image fly deploy
# fills in) and Alloy. In a multi-container Machine fly secrets reach only
# the containers that list them, so each container names its own.
# Alloy takes about 95 s to accept OTLP after a cold start; telemetry sent
# before that is dropped (stdout logs stay in `fly logs`). No container
# healthcheck: with one, the Machine hung at "configuring containers".
sidecar_config() {
  # shellcheck disable=SC2086 # word splitting of the name list is intended
  cat <<JSON
{
  "containers": [
    {
      "name": "app",
      "image": "$registry/$1:${tag:-deploy}",
      "env": {
        "APP_PROFILE": "fly",
        "APP__TELEMETRY__OTLP__ENDPOINT": "http://127.0.0.1:4318"
      },
      "secrets": [$(secret_refs $secret_names)],
      "depends_on": [{ "name": "alloy", "condition": "started" }]
    },
    {
      "name": "alloy",
      "image": "grafana/alloy:$ALLOY_VERSION",
      "files": [
        { "guest_path": "/etc/alloy/config.alloy",
          "local_path": "$root/deploy/fly/alloy/config.alloy" }
      ],
      "secrets": [$(secret_refs GRAFANA_OTLP_ENDPOINT GRAFANA_OTLP_AUTH)]
    }
  ]
}
JSON
}

deploy() {
  name=$1; shift
  config="deploy/fly/$name.toml"
  if [ "$telemetry" = sidecar ]; then
    tmp=$(mktemp -d)
    sidecar_config "$prefix-$name" > "$tmp/machine.json"
    # fly.toml cannot take the containers list itself: point its
    # [experimental] section at the generated JSON.
    { cat "$config"
      printf '\n[experimental]\n  machine_config = "%s"\n  container = "app"\n' \
        "$tmp/machine.json"
    } > "$tmp/fly.toml"
    config="$tmp/fly.toml"
  fi
  if [ -n "$tag" ]; then
    docker push "$registry/$prefix-$name:$tag"
    fly deploy . -c "$config" -a "$prefix-$name" \
      --image "$registry/$prefix-$name:$tag" --ha=false "$@"
  else
    fly deploy . -c "$config" -a "$prefix-$name" \
      --dockerfile deploy/docker/Dockerfile --ha=false "$@"
  fi
  [ "$telemetry" != sidecar ] || rm -rf "$tmp"
}

if [ "$only" = all ] || [ "$only" = user ]; then
  app="$prefix-user"
  ensure_app "$app"
  "$root/scripts/db/migrate.sh" user "$USER_DATABASE_URL"
  # The JWT key comes from .env.fly when it has one (the fly workflow, where
  # .keys/ does not persist), else is made once in .keys/ and reused, so
  # tokens survive a redeploy.
  [ -n "${APP__AUTH__JWT__PRIVATE_KEY_PEM:-}" ] ||
    eval "$("$root/scripts/gen-jwt-keys.sh" "$root/.keys")"
  {
    echo "APP__DATABASE__URL=$USER_DATABASE_URL"
    events_secrets
    # Sessions, sign-in counts and recovery codes stay in Redis with either broker.
    echo "APP__EVENTS__REDIS__URL=$REDIS_URL"
    # printf, not echo: some sh builtins expand the literal \n in the PEM value.
    printf '%s\n' "APP__AUTH__JWT__PRIVATE_KEY_PEM=$APP__AUTH__JWT__PRIVATE_KEY_PEM"
    oauth_settings
    notice_settings
    telemetry_secrets
  } > "$secrets_file"
  stage_secrets "$app" < "$secrets_file"
  deploy user --no-public-ips --flycast
fi

if [ "$only" = all ] || [ "$only" = board ]; then
  app="$prefix-board"
  ensure_app "$app"
  "$root/scripts/db/migrate.sh" board "$BOARD_DATABASE_URL"
  {
    echo "APP__DATABASE__URL=$BOARD_DATABASE_URL"
    events_secrets
    # Revoked members are looked up in Redis with either broker.
    echo "APP__EVENTS__REDIS__URL=$REDIS_URL"
    storage_settings
    telemetry_secrets
  } > "$secrets_file"
  stage_secrets "$app" < "$secrets_file"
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
  ENVOY_BOARD_TIMEOUT=60s \
  ENVOY_EDGE_CLIENT_SECRET="${EDGE_CLIENT_SECRET:-}" \
    "$root/scripts/envoy/render.sh" > "$build/envoy.yaml"
  fly deploy "$build" -c "$root/deploy/fly/edge.toml" -a "$app" \
    --dockerfile "$build/Dockerfile" --ha=false
  echo "edge: https://$app.fly.dev"
fi
