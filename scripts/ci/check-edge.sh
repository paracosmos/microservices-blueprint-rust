#!/usr/bin/env sh
# Checks the edge configuration without and with an edge client secret: Envoy
# loads the rendered config, the Helm chart lints, and each of the chart's
# rate-limit policies has every rule. A missing rule would leave some requests
# without a limit. Then checks that a service needs nothing but its values
# entry, and that a wrong entry is refused. Needs docker and helm.
#
#   scripts/ci/check-edge.sh
set -eu

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
image=$(sed -n 's/^FROM //p' deploy/envoy/Dockerfile)
chart=$(dirname deploy/helm/*/Chart.yaml)
# A fixed, throwaway value of the right shape (43 characters).
secret=$(printf '%043d' 0)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
chmod 755 "$tmp"

count() { # name expected pattern
  got=$(grep -cE "$3" "$tmp/chart.yaml" || true)
  [ "$got" = "$2" ] || { echo "FAIL $1: expected $2, got $got"; exit 1; }
  echo "ok   $1"
}

# The SecurityPolicies of chart.yaml and the routes they cover: "<policy> <route>".
secured() {
  awk '/^---/ { p = k = "" } /^kind:/ { k = $2 }
    k == "SecurityPolicy" && /^  name:/ { p = $2 }
    p != "" && /^      name:/ { print p, $2 }' "$tmp/chart.yaml"
}

# The HTTPRoutes of chart.yaml and their matches: "<route> <match>".
matched() {
  awk '/^---/ { r = k = "" } /^kind:/ { k = $2 }
    k == "HTTPRoute" && /^  name:/ { r = $2; print r > routes }
    r != "" && /^        - {"/ { sub(/^        - /, ""); print r, $0 }' routes="$tmp/httproutes" "$tmp/chart.yaml"
}

# The limited routes of the values: "<route> <public>".
helm template list scripts/ci/service-routes -f "$chart/values.yaml" | sed -n 's/^ *route //p' > "$tmp/routes"
awk '$8 != "-" { print $2, $7 }' "$tmp/routes" > "$tmp/limited"
limited=$(wc -l < "$tmp/limited" | tr -d ' ')
[ "$limited" -gt 0 ] || { echo "FAIL no limited route in the values"; exit 1; }

for value in "" "$secret"; do
  if [ -n "$value" ]; then echo "edge client secret: set"; else echo "edge client secret: not set"; fi
  ENVOY_EDGE_CLIENT_SECRET=$value scripts/envoy/render.sh > "$tmp/envoy.yaml"
  docker run --rm -v "$tmp/envoy.yaml:/e.yaml:ro" "$image" --mode validate -c /e.yaml
  helm lint --strict "$chart" --set-string "gateway.trustedClient.secret=$value"
  helm template edge "$chart" --set-string "gateway.trustedClient.secret=$value" > "$tmp/chart.yaml"
  # One policy a limited route; rules by address come in pairs (IPv4 and IPv6).
  count "policies" "$limited" '^kind: BackendTrafficPolicy$'
  count "routes drop x-edge-*" "$(grep -c '^      backendRefs:$' "$tmp/chart.yaml")" \
    'RequestHeaderModifier.*x-edge-client-ip|x-edge-client-ip.*RequestHeaderModifier'
  if [ -n "$value" ]; then
    count "a bucket per user" "$limited" 'x-edge-client-ip, type: Distinct'
    count "secret without an address" $((limited * 2)) 'x-edge-client-ip, .*invert: true'
    count "no or wrong secret" $((limited * 2)) 'x-edge-client-secret, .*invert: true'
    count "limits" $((limited * 5)) 'limit: \{ requests: '
  else
    count "no header rules" 0 'name: x-edge-client'
    count "limits" $((limited * 2)) 'limit: \{ requests: '
  fi
  secured > "$tmp/secured"
  while read -r route public; do
    if [ "$public" = true ]; then policy=edge-public; else policy=edge-members; fi
    grep -qx "$policy edge-$route" "$tmp/secured" || { echo "FAIL $route: no token check"; exit 1; }
  done < "$tmp/limited"
  echo "ok   limited routes check tokens"

  matched > "$tmp/matched"
  while read -r _ route _ match path method public limit; do
    if [ "$limit" != - ]; then at=edge-$route; elif [ "$public" = true ]; then at=edge-public; else at=edge-members; fi
    want="{\"path\":{\"type\":\"$match\",\"value\":\"$path\"}}"
    [ "$method" = - ] || want="{\"method\":\"$method\",${want#?}"
    grep -qxF -- "$at $want" "$tmp/matched" || { echo "FAIL $route: not in $at"; exit 1; }
  done < "$tmp/routes"
  echo "ok   every route is where its token rule is"
  [ "$(sort "$tmp/httproutes")" = "$(cut -d' ' -f2 "$tmp/secured" | sort)" ] ||
    { echo "FAIL not every HTTPRoute has exactly one SecurityPolicy"; exit 1; }
  [ "$(sed -n 's/^    optional: //p' "$tmp/chart.yaml" | tr '\n' ' ')" = "true false " ] ||
    { echo "FAIL the members policy must need a token"; exit 1; }
  echo "ok   every HTTPRoute checks tokens, members need one"
done

# As with the kept values of a release from before this setting.
helm template edge "$chart" --set gateway.trustedClient=null > /dev/null
echo "ok   no trustedClient value"

if helm template edge "$chart" --set-string gateway.trustedClient.secret=short >/dev/null 2>"$tmp/error"; then
  echo "FAIL the chart accepts a malformed secret"; exit 1
fi
grep -q 'base64url' "$tmp/error"

# A service nobody named in a template: an open, a limited and a members route,
# and a job.
cat > "$tmp/edge-check.yaml" <<'EOF'
services:
  edge-check:
    enabled: true
    image: mbr-edge-check
    replicas: 1
    port: 65099
    public: true
    existingSecret: edge-check-secrets
    routes:
      edge-check-open: { path: /api/v1/edge-check, public: true }
      edge-check-orders: { path: /api/v1/edge-check/orders, method: POST, perMinute: 7777 }
      edge-check-carts: { path: /api/v1/edge-check/carts }
    jobs:
      tidy: { schedule: "0 4 * * *" }
EOF
names=$(scripts/services.sh)
others=$(printf '%s' "$names" | tr '\n' '|')
only="--set services.edge-check.jwks=true"
for name in $names; do only="$only --set services.$name.enabled=false"; done

render() { # helm arguments
  helm template edge "$chart" -f "$tmp/edge-check.yaml" "$@" > "$tmp/chart.yaml"
  awk '/^---/ { k = "" } /^kind:/ { k = $2 } k != "" && /^  name:/ { print k "/" $2; k = "" }' \
    "$tmp/chart.yaml" > "$tmp/resources"
  secured > "$tmp/secured"
}
has() { # name file line
  grep -qxF "$3" "$tmp/$2" || { echo "FAIL $1: no $3"; exit 1; }
}

render
for r in Deployment/edge-check Service/edge-check HTTPRoute/edge-edge-check-orders BackendTrafficPolicy/edge-edge-check-orders CronJob/edge-check-tidy; do
  has "an added service" resources "$r"
done
has "an added service" secured "edge-members edge-edge-check-orders"
count "an added service: edge rules" 3 '^          port: 65099$'
count "an added service: its limit" 2 'limit: \{ requests: 7777, unit: Minute \}'

# shellcheck disable=SC2086 # a list of arguments
render $only
count "only another service: no other one" 0 "name: ($others)(-.*)?\$|//($others)\.|mbr-($others)"
count "only another service: its JWKS" 2 'uri: http://edge-check\..*:65099/\.well-known/jwks\.json'

render --set services.edge-check.jobs.tidy.enabled=false
count "a job turned off" 0 'name: edge-check-tidy$'

# shellcheck disable=SC2086 # a list of arguments
render $only --set services.edge-check.routes.edge-check-carts=null --set services.edge-check.routes.edge-check-orders=null
count "no members route: nothing to secure" 0 'name: edge-members$'

refuse() { # name message helm-arguments
  label=$1 message=$2; shift 2
  if helm template edge "$chart" -f "$tmp/edge-check.yaml" "$@" > /dev/null 2> "$tmp/error"; then
    echo "FAIL $label: accepted"; exit 1
  fi
  grep -qF -- "$message" "$tmp/error" || { echo "FAIL $label:"; cat "$tmp/error"; exit 1; }
  echo "ok   refused: $label"
}
route=services.edge-check.routes
refuse "no JWKS" "found 0" --set services.user.jwks=false
refuse "two JWKS" "found 2" --set services.edge-check.jwks=true
refuse "the same match twice" "declares the same match as" --set $route.x.path=/api/v1/posts
refuse "the same limited name twice" "needs its own name" --set $route.search.path=/x --set $route.search.perMinute=1
refuse "a limited route named public" "needs its own name" --set $route.public.path=/x --set $route.public.perMinute=1
refuse "no path" "$route.x.path must look like" --set $route.x.public=true
refuse "a relative path" "$route.x.path must look like" --set $route.x.path=api
refuse "a trailing slash" "$route.x.path must look like" --set $route.x.path=/api/v1/users/ --set $route.x.public=true
refuse "an internal path" "internal paths are never" --set $route.x.path=/x/Internal/y --set $route.x.match=Exact
refuse "a second JWKS route" "same match as services.<name>.jwks" --set $route.x.path=/.well-known/jwks.json --set $route.x.match=Exact
refuse "an empty match" "$route.x.match must be" --set $route.x.path=/x --set-string $route.x.match=
refuse "an unknown match" "$route.x.match must be" --set $route.x.path=/x --set $route.x.match=Prefix
regex="must be an /api path of names and [^/]+ segments"
refuse "a regular expression outside /api" "$regex" --set "$route.x.path=/x/[^/]+" --set $route.x.match=RegularExpression
refuse "a regular expression with spaces" "$regex" --set "$route.x.path=/api/v1/a b" --set $route.x.match=RegularExpression
refuse "a regular expression with an alternative" "$regex" --set "$route.x.path=/api/x|/.*" --set $route.x.match=RegularExpression
refuse "a regular expression with another class" "$regex" --set "$route.x.path=/api/v1/[i]nternal/x" --set $route.x.match=RegularExpression
refuse "a regular expression with any path" "$regex" --set "$route.x.path=/api/.*" --set $route.x.match=RegularExpression
refuse "a regular expression with a dot" "$regex" --set "$route.x.path=/api/v1/........" --set $route.x.match=RegularExpression
refuse "an internal regular expression" "internal paths are never" --set "$route.x.path=/api/internal/[^/]+" --set $route.x.match=RegularExpression
refuse "an unknown method" "$route.x.method must be" --set $route.x.path=/x --set $route.x.method=post
refuse "public that is not a boolean" "$route.x.public must be" --set $route.x.path=/x --set-string $route.x.public=false
for n in 0 -1 1.5 many null; do
  refuse "perMinute $n" "$route.x.perMinute must be" --set-json "$route.x={\"path\":\"/x\",\"perMinute\":$([ $n = many ] && echo '"many"' || echo $n)}"
done
refuse "a typo in a route" 'unknown key "perMinutes"' --set $route.x.path=/x --set $route.x.perMinutes=5
refuse "routes the edge cannot reach" "services.edge-check: routes and jwks need public: true" --set services.edge-check.public=false
refuse "the old public paths" "gateway.publicPaths moved" --set 'gateway.publicPaths.exact={/x}'
refuse "the old rate limits" "gateway.rateLimit moved" --set gateway.rateLimit.authPerMinute=5
refuse "a job without a schedule" "services.edge-check.jobs.x.schedule is required" --set services.edge-check.jobs.x.timeZone=Etc/UTC
refuse "a typo in a job" 'unknown key "cron"' --set services.edge-check.jobs.tidy.cron=x
refuse "a job switch that is not a boolean" "services.edge-check.jobs.tidy.enabled must be" --set-string services.edge-check.jobs.tidy.enabled=false
refuse "the old jobs" "jobs moved" --set jobs.purgeWithdrawn.enabled=false
echo "all passed"
