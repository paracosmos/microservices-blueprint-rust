#!/usr/bin/env sh
# Renders deploy/envoy/envoy.yaml.tmpl to stdout. Values come from the
# environment; defaults suit local development (services on the host).
#
#   ENVOY_USER_HOST, ENVOY_USER_PORT     user HTTP     (host.docker.internal:8082)
#   ENVOY_BOARD_HOST, ENVOY_BOARD_PORT   board HTTP    (host.docker.internal:8083)
#   ENVOY_CORS_ORIGINS                   comma-separated exact origins, e.g.
#                                        https://app.example.com (default: none)
#   ENVOY_XFF_TRUSTED_HOPS               proxies in front of Envoy: 1 on fly.io, 0 locally
#   ENVOY_BOARD_TIMEOUT                  board route timeout (default 30s; longer on fly,
#                                        set by scripts/fly/deploy.sh, so the request that wakes board waits)
#   ENVOY_MAX_HEAP_BYTES                 overload manager limit (default 128 MiB)
#   ENVOY_AUTH_RATE_PER_MINUTE           /api/v1/auth/* calls per client address (default 20)
#   ENVOY_SIGN_UP_RATE_PER_MINUTE        sign-ups per client address (default 5)
#
#   scripts/envoy/render.sh > envoy.yaml
set -eu

here=$(cd "$(dirname "$0")" && pwd)
tmpl=${ENVOY_TEMPLATE:-$here/../../deploy/envoy/envoy.yaml.tmpl}

origins="[]"
if [ -n "${ENVOY_CORS_ORIGINS:-}" ]; then
  origins=""
  old_ifs=$IFS; IFS=,
  for o in $ENVOY_CORS_ORIGINS; do
    o=$(printf '%s' "$o" | tr -d ' ')
    [ -n "$o" ] && origins="$origins{ exact: \"$o\" }, "
  done
  IFS=$old_ifs
  origins="[ ${origins%, } ]"
fi

sed \
  -e "s|@USER_HOST@|${ENVOY_USER_HOST:-host.docker.internal}|g" \
  -e "s|@USER_PORT@|${ENVOY_USER_PORT:-8082}|g" \
  -e "s|@BOARD_HOST@|${ENVOY_BOARD_HOST:-host.docker.internal}|g" \
  -e "s|@BOARD_PORT@|${ENVOY_BOARD_PORT:-8083}|g" \
  -e "s|@BOARD_TIMEOUT@|${ENVOY_BOARD_TIMEOUT:-30s}|g" \
  -e "s|@XFF_TRUSTED_HOPS@|${ENVOY_XFF_TRUSTED_HOPS:-0}|g" \
  -e "s|@MAX_HEAP_BYTES@|${ENVOY_MAX_HEAP_BYTES:-134217728}|g" \
  -e "s|@AUTH_RATE_PER_MINUTE@|${ENVOY_AUTH_RATE_PER_MINUTE:-20}|g" \
  -e "s|@SIGN_UP_RATE_PER_MINUTE@|${ENVOY_SIGN_UP_RATE_PER_MINUTE:-5}|g" \
  -e "s|@CORS_ORIGINS@|$origins|g" \
  "$tmpl"
