#!/usr/bin/env sh
# Tests the edge's rate limits with real requests: a trusted front end's users
# each get their own bucket, everyone else counts by connection, and the
# x-edge-* headers never reach a service. Needs docker and curl.
#
#   scripts/envoy/test-limits.sh
set -eu

root=$(cd "$(dirname "$0")/../.." && pwd)
image=$(sed -n 's/^FROM //p' "$root/deploy/envoy/Dockerfile")
# A fixed, throwaway value of the right shape (43 characters).
secret=$(printf '%043d' 0)
wrong=$(printf '%043d' 1)
tmp=$(mktemp -d)
container=
fails=0
trap '[ -z "$container" ] || docker rm -f "$container" >/dev/null; rm -rf "$tmp"' EXIT

check() { # name expected actual
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected $2, got $3"; fails=$((fails + 1)); fi
}

# A second listener stands in for user and board: it answers 200 and repeats
# the request headers it got as response headers.
upstream='
    - name: upstream
      address:
        socket_address: { address: 127.0.0.1, port_value: 9000 }
      filter_chains:
        - filters:
            - name: envoy.filters.network.http_connection_manager
              typed_config:
                "@type": type.googleapis.com/envoy.extensions.filters.network.http_connection_manager.v3.HttpConnectionManager
                stat_prefix: upstream
                http_filters:
                  - name: envoy.filters.http.router
                    typed_config:
                      "@type": type.googleapis.com/envoy.extensions.filters.http.router.v3.Router
                route_config:
                  virtual_hosts:
                    - name: upstream
                      domains: ["*"]
                      routes:
                        - match: { prefix: / }
                          direct_response: { status: 200 }
                          response_headers_to_add:
                            - header: { key: got-probe, value: "%REQ(x-request-id)%" }
                            - header: { key: got-secret, value: "%REQ(x-edge-client-secret)%" }
                            - header: { key: got-ip, value: "%REQ(x-edge-client-ip)%" }'

# Starts a fresh Envoy (empty buckets) with the edge secret $1.
start() {
  [ -z "$container" ] || docker rm -f "$container" >/dev/null
  ENVOY_EDGE_CLIENT_SECRET=$1 ENVOY_USER_HOST=127.0.0.1 ENVOY_USER_PORT=9000 \
  ENVOY_BOARD_HOST=127.0.0.1 ENVOY_BOARD_PORT=9000 \
    "$root/scripts/envoy/render.sh" > "$tmp/rendered.yaml"
  while IFS= read -r line; do
    printf '%s\n' "$line"
    [ "$line" != "  listeners:" ] || printf '%s\n' "${upstream#?}"
  done < "$tmp/rendered.yaml" > "$tmp/envoy.yaml"
  chmod 755 "$tmp"; chmod 644 "$tmp/envoy.yaml"
  container=$(docker run -d -p 127.0.0.1::8080 -v "$tmp/envoy.yaml:/etc/envoy/envoy.yaml:ro" \
    "$image" -c /etc/envoy/envoy.yaml --concurrency 1)
  edge="http://$(docker port "$container" 8080/tcp | head -1)"
  tries=0
  until curl -fs -o /dev/null "$edge/health/ready"; do
    tries=$((tries + 1))
    [ "$tries" -lt 50 ] || { docker logs "$container" 2>&1 | tail -20; exit 1; }
    sleep 0.2
  done
}

# Sends $3 requests ($1 method, $2 path) and prints "<count of 200> <last status>".
# The rest are headers; @N@ in them becomes the request's number. One curl run
# on one connection: buckets refill all the time, so a slow burst would pass.
send() {
  method=$1 path=$2 count=$3; shift 3
  n=0
  while [ "$n" -lt "$count" ]; do
    n=$((n + 1))
    [ "$n" -eq 1 ] || echo next
    printf 'url = "%s"\nrequest = "%s"\noutput = "/dev/null"\nwrite-out = "%%{http_code}\\n"\nsilent\n' "$edge$path" "$method"
    for h in "$@"; do printf 'header = "%s"\n' "$h"; done | sed "s/@N@/$n/"
  done > "$tmp/requests"
  curl -K "$tmp/requests" > "$tmp/statuses"
  echo "$(grep -c '^200$' "$tmp/statuses" || true) $(tail -1 "$tmp/statuses")"
}

# The limited routes: name, method, path, requests a minute.
routes='sign-in POST /api/v1/auth/signin 20
sign-up POST /api/v1/users 5
recovery POST /api/v1/users/recovery/request 20
password-reset POST /api/v1/users/password-reset/request 20
search GET /api/v1/posts/search?q=a 60'

# On a fresh Envoy with the edge secret $2, every route stops at its limit
# although x-edge-client-ip changes with each request. $1 names the case.
one_bucket() {
  label=$1; start "$2"; shift 2
  while read -r name method path limit; do
    check "$name: $label" "$limit 429" "$(send "$method" "$path" $((limit + 1)) "$@")"
  done <<EOF
$routes
EOF
}

start "$secret"
while read -r name method path limit; do
  check "$name: a user's own limit" "$limit 429" \
    "$(send "$method" "$path" $((limit + 1)) "x-edge-client-secret: $secret" 'x-edge-client-ip: 192.0.2.1')"
  check "$name: another user is not affected" "1 200" \
    "$(send "$method" "$path" 1 "x-edge-client-secret: $secret" 'x-edge-client-ip: 192.0.2.2')"
done <<EOF
$routes
EOF

# The user of 192.0.2.1 used up the limit on the request path above.
confirm=/api/v1/users/password-reset/confirm
check "password-reset: confirm shares the limit" "0 429" \
  "$(send POST "$confirm" 1 "x-edge-client-secret: $secret" 'x-edge-client-ip: 192.0.2.1')"
check "password-reset: confirm is open without a token" "1 200" \
  "$(send POST "$confirm" 1 "x-edge-client-secret: $secret" 'x-edge-client-ip: 192.0.2.2')"

# On a limited route and on one without a limit.
for path in /api/v1/auth/signin /api/v1/terms; do
  got=$(curl -s -o /dev/null -D - -H "x-edge-client-secret: $secret" -H 'x-edge-client-ip: 192.0.2.3' "$edge$path" | tr -d '\r')
  check "$path: the service gets the request" 1 "$(printf '%s\n' "$got" | grep -c '^got-probe: .')"
  check "$path: but not x-edge-*" 0 "$(printf '%s\n' "$got" | grep -cE '^got-(secret|ip): [^-]' || true)"
done

one_bucket "no secret" "$secret" 'x-edge-client-ip: 192.0.2.@N@'
one_bucket "wrong secret" "$secret" "x-edge-client-secret: $wrong" 'x-edge-client-ip: 192.0.2.@N@'
one_bucket "secret without an address" "$secret" "x-edge-client-secret: $secret"
one_bucket "edge secret not set" "" "x-edge-client-secret: $secret" 'x-edge-client-ip: 192.0.2.@N@'

for bad in 'a|b' "é$secret" "$(printf '%042d' 0)" "$secret
$secret"; do
  if out=$(LC_ALL=en_US.UTF-8 ENVOY_EDGE_CLIENT_SECRET=$bad "$root/scripts/envoy/render.sh" 2>&1); then got=accepted; else got=refused; fi
  case $out in *"$bad"*) got="$got, printed" ;; esac
  check "malformed edge secret" refused "$got"
done

if [ "$fails" -ne 0 ]; then echo "$fails failed"; exit 1; fi
echo "all passed"
