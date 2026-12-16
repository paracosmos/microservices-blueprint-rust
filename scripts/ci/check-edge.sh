#!/usr/bin/env sh
# Checks the edge configuration without and with an edge client secret: Envoy
# loads the rendered config, the Helm chart lints, and each of the chart's
# rate-limit policies has every rule. A missing rule would leave some requests
# without a limit. Needs docker and helm.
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

for value in "" "$secret"; do
  if [ -n "$value" ]; then echo "edge client secret: set"; else echo "edge client secret: not set"; fi
  ENVOY_EDGE_CLIENT_SECRET=$value scripts/envoy/render.sh > "$tmp/envoy.yaml"
  docker run --rm -v "$tmp/envoy.yaml:/e.yaml:ro" "$image" --mode validate -c /e.yaml
  helm lint --strict "$chart" --set-string "gateway.trustedClient.secret=$value"
  helm template edge "$chart" --set-string "gateway.trustedClient.secret=$value" > "$tmp/chart.yaml"
  # Seven policies; rules by address come in pairs (IPv4 and IPv6).
  count "policies" 7 '^kind: BackendTrafficPolicy$'
  count "routes drop x-edge-*" 11 'RequestHeaderModifier.*x-edge-client-ip|x-edge-client-ip.*RequestHeaderModifier'
  if [ -n "$value" ]; then
    count "a bucket per user" 7 'x-edge-client-ip, type: Distinct'
    count "secret without an address" 14 'x-edge-client-ip, .*invert: true'
    count "no or wrong secret" 14 'x-edge-client-secret, .*invert: true'
    count "limits" 35 'limit: \{ requests: '
  else
    count "no header rules" 0 'name: x-edge-client'
    count "limits" 14 'limit: \{ requests: '
  fi
done

# As with the kept values of a release from before this setting.
helm template edge "$chart" --set gateway.trustedClient=null > /dev/null
echo "ok   no trustedClient value"

if helm template edge "$chart" --set-string gateway.trustedClient.secret=short >/dev/null 2>"$tmp/error"; then
  echo "FAIL the chart accepts a malformed secret"; exit 1
fi
grep -q 'base64url' "$tmp/error"
echo "all passed"
