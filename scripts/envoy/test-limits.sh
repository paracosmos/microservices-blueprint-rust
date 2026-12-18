#!/usr/bin/env sh
# Tests the edge with real requests against the routes the Helm chart declares
# (services.<name>.routes): each reaches its service, needs a token or not, and
# stops at its limit. A trusted front end's users each get their own bucket,
# everyone else counts by connection, and the x-edge-* headers never reach a
# service. Needs docker, helm, curl, openssl and perl.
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

# The declared routes: service, name, port, match, path, method, public, limit.
helm template list "$root/scripts/ci/service-routes" -f "$(ls "$root"/deploy/helm/*/values.yaml)" |
  sed -n 's/^ *route //p' > "$tmp/routes"
[ -s "$tmp/routes" ] || { echo "FAIL no routes in the chart values"; exit 1; }

# A signed-in member: a token signed by a key that the stand-in services serve.
b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
openssl genrsa -out "$tmp/key.pem" 2048 2> /dev/null
modulus=$(openssl rsa -in "$tmp/key.pem" -noout -modulus | sed 's/^Modulus=//' | perl -ne 'chomp; print pack("H*", $_)' | b64url)
jwks="{\"keys\":[{\"kty\":\"RSA\",\"alg\":\"RS256\",\"use\":\"sig\",\"kid\":\"t\",\"e\":\"AQAB\",\"n\":\"$modulus\"}]}"
token=$(printf '{"alg":"RS256","kid":"t"}' | b64url).$(printf '{"iss":"blueprint-auth","aud":"blueprint","sub":"1","exp":%s}' $(($(date +%s) + 3600)) | b64url)
token=$token.$(printf %s "$token" | openssl dgst -sha256 -sign "$tmp/key.pem" -binary | b64url)

# A second listener per service stands in for it, on its port in the values:
# it answers 200 and repeats the request headers it got as response headers.
upstream() { # service port
  cat <<EOF
    - name: upstream-$1
      address:
        socket_address: { address: 127.0.0.1, port_value: $2 }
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
                        - match: { path: /.well-known/jwks.json }
                          direct_response: { status: 200, body: { inline_string: '$jwks' } }
                        - match: { prefix: / }
                          direct_response: { status: 200 }
                          response_headers_to_add:
                            - header: { key: got-service, value: $1 }
                            - header: { key: got-secret, value: "%REQ(x-edge-client-secret)%" }
                            - header: { key: got-ip, value: "%REQ(x-edge-client-ip)%" }
EOF
}
cut -d' ' -f1,3 "$tmp/routes" | sort -u > "$tmp/services"
while read -r service port; do
  upstream "$service" "$port"
  upper=$(printf %s "$service" | tr 'a-z-' 'A-Z_')
  export "ENVOY_${upper}_HOST=127.0.0.1" "ENVOY_${upper}_PORT=$port"
done < "$tmp/services" > "$tmp/upstreams"

# Starts a fresh Envoy (empty buckets) with the edge secret $1.
start() {
  [ -z "$container" ] || docker rm -f "$container" >/dev/null
  ENVOY_EDGE_CLIENT_SECRET=$1 "$root/scripts/envoy/render.sh" > "$tmp/rendered.yaml"
  while IFS= read -r line; do
    printf '%s\n' "$line"
    [ "$line" != "  listeners:" ] || cat "$tmp/upstreams"
  done < "$tmp/rendered.yaml" > "$tmp/envoy.yaml"
  chmod 755 "$tmp"; chmod 644 "$tmp/envoy.yaml"
  container=$(docker run -d -p 127.0.0.1::8080 -v "$tmp/envoy.yaml:/etc/envoy/envoy.yaml:ro" \
    "$image" -c /etc/envoy/envoy.yaml --concurrency 1)
  edge="http://$(docker port "$container" 8080/tcp | head -1)"
  tries=0
  # Ready once Envoy has the stand-in's key: the members route takes the token.
  until curl -fs -o /dev/null -H "authorization: Bearer $token" "$edge$members"; do
    tries=$((tries + 1))
    [ "$tries" -lt 100 ] || { docker logs "$container" 2>&1 | tail -20; exit 1; }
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

# A request path of a route: below a prefix, the path itself for an exact one,
# and for a regular expression the path with x for each [^/]+.
sample() {
  case $1 in
    Exact) echo "$2" ;;
    RegularExpression) printf '%s\n' "$2" | sed 's|\[^/\]+|x|g' ;;
    *) echo "$2/x" ;;
  esac
}

# The members route that start() waits for, without a limit to use up.
members=$(awk '$4 == "PathPrefix" && $7 == "false" && $8 == "-" { print $5 "/x"; exit }' "$tmp/routes")
[ -n "$members" ] || { echo "FAIL no members route in the chart values"; exit 1; }

# The limited routes: name, method, request path, limit, public.
while read -r _ name _ match path method public limit; do
  [ "$limit" != - ] || continue
  echo "$name $method $(sample "$match" "$path") $limit $public"
done < "$tmp/routes" > "$tmp/limited"

# Prints "<status> <service that got it>" and the x-edge-* values it got, if any.
probe() { # method path headers...
  method=$1 path=$2; shift 2
  for h in "$@"; do printf 'header = "%s"\n' "$h"; done > "$tmp/headers"
  curl -s -o /dev/null -D - -X "$method" -K "$tmp/headers" "$edge$path" | tr -d '\r' |
    awk 'NR == 1 { s = $2 } $1 == "got-service:" { s = s " " $2 }
      /^got-(secret|ip): [^-]/ { s = s " and " $1 } END { print s }'
}

# On a fresh Envoy with the edge secret $2, every route stops at its limit
# although x-edge-client-ip changes with each request. $1 names the case.
one_bucket() {
  label=$1; start "$2"; shift 2
  while read -r name method path limit public; do
    if [ "$public" = true ]; then auth="x-none: 1"; else auth="authorization: Bearer $token"; fi
    [ "$method" != - ] || method=GET
    check "$name: $label" "$limit 429" "$(send "$method" "$path" $((limit + 1)) "$auth" "$@")"
  done < "$tmp/limited"
}

# A new client address, so that no probe uses up a limit.
n=0
client() { n=$((n + 1)); ip=198.18.$((n / 250)).$((n % 250 + 1)); }

# Every declared route: the service it reaches, with and without a token.
start "$secret"
while read -r service name _ match path method public _; do
  url=$(sample "$match" "$path")
  if [ "$method" = - ]; then methods="GET POST PUT PATCH DELETE"; else methods=$method; fi
  for m in $methods; do
    client
    check "$name: $m with a token" "200 $service" \
      "$(probe "$m" "$url" "x-edge-client-secret: $secret" "x-edge-client-ip: $ip" "authorization: Bearer $token")"
    if [ "$public" = true ]; then want="200 $service"; else want=401; fi
    client
    check "$name: $m without a token" "$want" \
      "$(probe "$m" "$url" "x-edge-client-secret: $secret" "x-edge-client-ip: $ip")"
  done
  client
  check "$name: a bad token" 401 \
    "$(probe "$m" "$url" "x-edge-client-secret: $secret" "x-edge-client-ip: $ip" "authorization: Bearer x.y.z")"
  if [ "$method" != - ] && [ "$public" = true ]; then
    check "$name: PUT without a token" 401 "$(probe PUT "$url")"
  fi
done < "$tmp/routes"

# The other way round: the static edge matches no path and limits no route that
# the chart does not declare, except its own (health, JWKS, /api, the 404s).
awk '{ print $4, $5 }' "$tmp/routes" | sort -u > "$tmp/declared"
grep -vE '^ *#' "$root/deploy/envoy/envoy.yaml.tmpl" | perl -ne '
    next unless m!\b(path|prefix|path_separated_prefix|regex|path_match_policy): ["/]! && !m!path: "%REQ!;
    next if m!regex: "(\(\?i\)\(\.\*/\)\?internal\(/\.\*\)\?|GET\|HEAD)"!;
    next if m!\bpath: /(health/(live|ready)|\.well-known/jwks\.json) ! || m!path_separated_prefix: /api ! || m!\bprefix: / !;
    if (m!regex: "(/api/v1/)\(([a-z/|-]+)\)\(/\.\*\)\?"!) { print "PathPrefix $1$_\n" for split /\|/, $2 }
    elsif (m!regex: "(/api/[^"]+)"!) { print "RegularExpression $1\n" }
    elsif (m!path_separated_prefix: (/[^ }]+)!) { print "PathPrefix $1\n" }
    elsif (m!\bpath: (/[^ }]+)!) { print "Exact $1\n" }
    else { print "unreadable $_" }' | sort -u > "$tmp/static"
[ -s "$tmp/static" ] || { echo "FAIL no paths read from the static edge"; exit 1; }
check "static edge: only declared paths" "" "$(comm -13 "$tmp/declared" "$tmp/static")"
check "static edge: only declared limits" "$(wc -l < "$tmp/limited" | tr -d ' ')" \
  "$(grep -cE '^ {26}typed_per_filter_config:' "$root/deploy/envoy/envoy.yaml.tmpl")"

while read -r name method path limit public; do
  [ "$method" != - ] || method=POST
  if [ "$public" = true ]; then auth="x-none: 1"; else auth="authorization: Bearer $token"; fi
  check "$name: a user's own limit" "$limit 429" \
    "$(send "$method" "$path" $((limit + 1)) "$auth" "x-edge-client-secret: $secret" 'x-edge-client-ip: 192.0.2.1')"
  check "$name: another user is not affected" "1 200" \
    "$(send "$method" "$path" 1 "$auth" "x-edge-client-secret: $secret" 'x-edge-client-ip: 192.0.2.2')"
done < "$tmp/limited"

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
