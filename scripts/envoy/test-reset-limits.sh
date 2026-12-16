#!/usr/bin/env sh
# Checks the edge rules of the password reset paths: open without a token and
# limited per client address, in the rendered Envoy config and in the Helm
# chart. Needs docker, helm and curl.
#
#   scripts/envoy/test-reset-limits.sh
set -eu

here=$(cd "$(dirname "$0")" && pwd)
image=${ENVOY_IMAGE:-envoyproxy/envoy:distroless-v1.40.2}
paths="/api/v1/users/password-reset/request /api/v1/users/password-reset/confirm"
work=$(mktemp -d)
id=""
cleanup() {
  [ -z "$id" ] || docker rm -f "$id" >/dev/null
  rm -rf "$work"
}
trap cleanup EXIT
fail() { echo "FAIL $1"; exit 1; }

# Nothing listens behind the edge, so a request it lets through ends as 503.
ENVOY_USER_HOST=127.0.0.1 ENVOY_USER_PORT=9 ENVOY_BOARD_HOST=127.0.0.1 ENVOY_BOARD_PORT=9 \
  ENVOY_AUTH_RATE_PER_MINUTE=20 "$here/render.sh" > "$work/envoy.yaml"
chmod 755 "$work"
chmod 644 "$work/envoy.yaml"
id=$(docker run -d -p 127.0.0.1::8080 -v "$work/envoy.yaml:/e.yaml:ro" "$image" -c /e.yaml)
edge="http://$(docker port "$id" 8080/tcp | head -n 1)"
curl -s -o /dev/null --retry 30 --retry-delay 1 --retry-all-errors "$edge/health/live" || fail "Envoy did not start"

status() { curl -s -o /dev/null -w '%{http_code}' -X POST "$edge$1"; }
n=0
while [ "$n" -lt 10 ]; do
  for path in $paths; do
    code=$(status "$path")
    [ "$code" = 503 ] || fail "$path: expected 503 from the missing upstream, got $code"
  done
  n=$((n + 1))
done
for path in $paths; do
  code=$(status "$path")
  [ "$code" = 429 ] || fail "$path: expected 429 past 20 requests a minute, got $code"
done
echo "ok   Envoy: both paths are open and share a limit of 20 a minute"

helm template blueprint "$here/../../deploy/helm/blueprint" > "$work/chart.yaml"
# Prints the YAML document of a kind and name.
document() {
  awk -v kind="kind: $1" -v name="  name: $2" '
    function flush() { if (k && n) printf "%s", doc; doc = ""; k = n = 0 }
    /^---/ { flush(); next }
    { doc = doc $0 "\n" }
    $0 == kind { k = 1 }
    $0 == name { n = 1 }
    END { flush() }' "$work/chart.yaml"
}
for path in $paths; do
  route="blueprint-password-reset-${path##*/}"
  document HTTPRoute "$route" | grep -qF "{\"type\":\"Exact\",\"value\":\"$path\"}" ||
    fail "Helm: no route for $path"
  policy=$(document BackendTrafficPolicy "$route")
  printf '%s' "$policy" | grep -q "name: $route\$" || fail "Helm: no limit for $path"
  printf '%s' "$policy" | grep -q "requests: 20," || fail "Helm: $path is not limited to 20 a minute"
  document SecurityPolicy blueprint-public | grep -q "name: $route\$" || fail "Helm: $path needs a token"
done
echo "ok   Helm: both paths are open and limited to 20 a minute each"
