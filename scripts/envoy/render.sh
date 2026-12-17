#!/usr/bin/env sh
# Renders deploy/envoy/envoy.yaml.tmpl to stdout. Values come from the
# environment; defaults suit local development (services on the host).
#
#   ENVOY_USER_HOST, ENVOY_USER_PORT     user HTTP     (host.docker.internal:8082)
#   ENVOY_BOARD_HOST, ENVOY_BOARD_PORT   board HTTP    (host.docker.internal:8083)
# new-service: defaults-doc
#   ENVOY_CORS_ORIGINS                   comma-separated exact origins, e.g.
#                                        https://app.example.com (default: none)
#   ENVOY_XFF_TRUSTED_HOPS               proxies in front of Envoy: 1 on fly.io, 0 locally
#   ENVOY_BOARD_TIMEOUT                  board route timeout (default 30s; longer on fly,
#                                        set by scripts/fly/deploy.sh, so the request that wakes board waits)
#   ENVOY_MAX_HEAP_BYTES                 overload manager limit (default 128 MiB)
#   ENVOY_AUTH_RATE_PER_MINUTE           /api/v1/auth/* calls per client address (default 20)
#   ENVOY_SIGN_UP_RATE_PER_MINUTE        sign-ups per client address (default 5)
#   ENVOY_EDGE_CLIENT_SECRET             secret of a front end whose x-edge-client-ip the
#                                        rate limits trust (default: none, trust nobody)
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

# The rate-limit actions: the client a trusted front end names, else the
# connection's address. The second is the exact opposite of the first, so
# every request counts in one bucket.
address="{ masked_remote_address: { v4_prefix_mask_len: 32, v6_prefix_mask_len: 64 } }"
secret=${ENVOY_EDGE_CLIENT_SECRET:-}
if [ -n "$secret" ]; then
  LC_ALL=C # A-Z in some locales also covers accented letters.
  case $secret in *[!A-Za-z0-9_-]*) bad=1 ;; *) bad= ;; esac
  if [ -n "$bad" ] || [ "${#secret}" -lt 43 ]; then
    echo "ENVOY_EDGE_CLIENT_SECRET must be 43 or more base64url characters" >&2
    exit 1
  fi
  match="{ name: x-edge-client-secret, string_match: { exact: \"$secret\" } }"
  limits="[{ actions: [{ header_value_match: { descriptor_key: edge_client, descriptor_value: trusted, headers: [$match] } }, { request_headers: { header_name: x-edge-client-ip, descriptor_key: edge_client_ip } }] }, { actions: [{ header_value_match: { descriptor_key: edge_client, descriptor_value: other, expect_match: false, headers: [$match, { name: x-edge-client-ip, present_match: true }] } }, $address] }]"
else
  limits="[{ actions: [{ generic_key: { descriptor_key: edge_client, descriptor_value: other } }, $address] }]"
fi

# The rules go in on stdin, so the secret stays out of the process list.
sed -f /dev/stdin "$tmpl" <<EOF
s|@USER_HOST@|${ENVOY_USER_HOST:-host.docker.internal}|g
s|@USER_PORT@|${ENVOY_USER_PORT:-8082}|g
s|@BOARD_HOST@|${ENVOY_BOARD_HOST:-host.docker.internal}|g
s|@BOARD_PORT@|${ENVOY_BOARD_PORT:-8083}|g
# new-service: defaults
s|@BOARD_TIMEOUT@|${ENVOY_BOARD_TIMEOUT:-30s}|g
s|@XFF_TRUSTED_HOPS@|${ENVOY_XFF_TRUSTED_HOPS:-0}|g
s|@MAX_HEAP_BYTES@|${ENVOY_MAX_HEAP_BYTES:-134217728}|g
s|@AUTH_RATE_PER_MINUTE@|${ENVOY_AUTH_RATE_PER_MINUTE:-20}|g
s|@SIGN_UP_RATE_PER_MINUTE@|${ENVOY_SIGN_UP_RATE_PER_MINUTE:-5}|g
s|@CORS_ORIGINS@|$origins|g
s|@CLIENT_RATE_LIMITS@|$limits|g
EOF
