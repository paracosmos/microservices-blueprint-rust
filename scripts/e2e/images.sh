#!/usr/bin/env sh
# Runs two built images (user, board) with PostgreSQL, RabbitMQ, Redis and Envoy from
# deploy/compose/dev.yml (profile app, which also migrates), then the smoke
# test. The fly workflow (.github/workflows/fly.yml) uses it to test the
# images before deploying; it works the same locally.
#
#   scripts/e2e/images.sh <user-image> <board-image> [memory]
#
#   memory   container limit, as on fly (default 256m)
#
# A throwaway stack (compose project blueprint-e2e) with its own JWT key; its
# containers and volumes are removed at the end. It publishes the same ports
# as the dev stack (5432, 5672, 6379, 8080, 8082, 8083, 15672), so stop that
# stack first.
# Needs Docker Compose 2.24 or later (env_file with required: false).
set -eu

user=${1:?usage: images.sh <user-image> <board-image> [memory]}
board=${2:?usage: images.sh <user-image> <board-image> [memory]}
memory=${3:-256m}

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
work=$(mktemp -d)
compose() { docker compose -p blueprint-e2e -f deploy/compose/dev.yml --profile app "$@"; }
cleanup() {
  compose down -v >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

keys=$("$root/scripts/gen-jwt-keys.sh" "$work/keys")
printf '%s\n' "$keys" | sed "s/^export //; s/='\(.*\)'$/=\1/" > "$work/env"
export SMOKE_ADMIN_EMAIL=admin@example.com SMOKE_ADMIN_PASSWORD=smoke-admin-passphrase-1
{
  echo "APP__ADMIN__BOOTSTRAP_EMAIL=$SMOKE_ADMIN_EMAIL"
  echo "APP__ADMIN__BOOTSTRAP_PASSWORD=$SMOKE_ADMIN_PASSWORD"
} >> "$work/env"
export APP_ENV_FILE="$work/env" USER_IMAGE="$user" BOARD_IMAGE="$board" APP_MEMORY="$memory"
export ENVOY_USER_HOST=user ENVOY_BOARD_HOST=board

start=$(date +%s)
compose up -d
for port in 8082 8083 8080; do
  until curl -sf "http://localhost:$port/health/ready" >/dev/null; do
    if [ $(($(date +%s) - start)) -ge 300 ]; then
      compose ps -a
      compose logs --tail 80
      exit 1
    fi
    sleep 2
  done
done
# Envoy resolves user and board by DNS, which Docker serves only once a
# container runs: wait until the edge routes to user, not just answers.
until curl -sf "http://localhost:8080/.well-known/jwks.json" >/dev/null; do
  if [ $(($(date +%s) - start)) -ge 300 ]; then
    compose logs --tail 80 envoy
    exit 1
  fi
  sleep 2
done
echo "services ready in $(($(date +%s) - start)) s"
docker stats --no-stream --format '{{.Name}} {{.MemUsage}}' blueprint-e2e-user-1 blueprint-e2e-board-1
# On a failure, the service logs show why (CI keeps nothing else).
# shellcheck disable=SC2046 # one argument a service
"$root/scripts/e2e/smoke.sh" || { compose logs --tail 80 $(scripts/services.sh); exit 1; }
