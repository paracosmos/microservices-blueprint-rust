#!/usr/bin/env bash
# Runs on a Micro node as root, installed as /opt/mbr-deploy/node.sh: the only
# commands OCI Run Command may run with sudo (docs/deploy-micro.md).
#
#   node.sh deploy <commit>      helm upgrade to a commit of main, wait, check
#   node.sh acme <thumbprint>    answer Let's Encrypt on port 8888 for 30 minutes
#
# Exit codes of deploy: 0 deployed and healthy; 3 failed, the previous release
# is back and healthy; anything else: keep the node out of the load balancer.
set -euo pipefail
umask 077
DIR=$(cd "$(dirname "$0")" && pwd)
REPO=paracosmos/microservices-blueprint-rust
NS=blueprint # namespace, release and Gateway
RESPONDER=/usr/local/lib/mbr/acme-responder.py
export KUBECONFIG=/etc/rancher/k3s/k3s.yaml PATH=$DIR/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin

say() { echo "$(date +%T) $*"; }
refuse() { echo "$*" >&2; exit 2; }
k() { k3s kubectl --request-timeout=60s -n "$NS" "$@"; }
envoy() { k3s kubectl --request-timeout=60s -n envoy-gateway-system "$@"; }
envoy_name() { envoy get deployment -l "gateway.envoyproxy.io/owning-gateway-name=$NS" -o name; }
# Slow and small on purpose: at Helm's own pace the API server of such a node
# misses its database deadlines and exits.
helm() { GOGC=50 command helm "$@" --qps 5 --burst-limit 10; }
private_ip() { hostname -I | awk '{ for (i = NF; i; i--) if ($i ~ /^10\.0\./) ip = $i; print ip }'; }

# Seconds left of the current phase, at least 1.
phase() { phase_end=$((SECONDS + $1)); }
left() { local s=$((phase_end - SECONDS)); echo $((s > 0 ? s : 1)); }

# What tells that Envoy is about to change: the generations of the two objects
# that describe it, and the pod template that is running now.
edge_spec() {
  local kind
  for kind in gateway envoyproxy; do
    k get "$kind" "$NS" --ignore-not-found -o jsonpath='{.metadata.uid}/{.metadata.generation} '
  done
}
edge_template() { envoy get "$(envoy_name)" -o json | jq -cS .spec.template | sha256sum; }
remember_edge() {
  spec_before=$(edge_spec)
  template_before=$(edge_template)
}

programmed() {
  k get gateway "$NS" -o json | jq -e '.metadata.generation as $g
    | any(.status.conditions[]?; .type == "Programmed" and .status == "True" and .observedGeneration == $g)' >/dev/null
}
# The controller changes the Envoy Deployment some time after the upgrade:
# without this wait the node would go back into service and then lose Envoy.
edge_settled() {
  local i template
  if [ "$(edge_spec)" != "$spec_before" ]; then
    envoy rollout status deployment/envoy-gateway --timeout="$(left)s" --request-timeout=0 >/dev/null || return 1
    until programmed; do
      [ "$(left)" -gt 1 ] || return 1
      sleep 5
    done
    for i in $(seq 60); do
      [ "$(left)" -gt 1 ] || return 1
      if template=$(edge_template) && [ "$template" != "$template_before" ]; then
        say "Envoy changed after $((i * 5)) s"
        break
      fi
      [ "$i" -lt 60 ] || say "Envoy settings changed, its pod did not"
      sleep 5
    done
  fi
  envoy rollout status "$(envoy_name)" --timeout="$(left)s" --request-timeout=0 >/dev/null
}

apps_ready() {
  local d
  for d in user board; do
    k rollout status "deployment/$d" --timeout="$(left)s" --request-timeout=0 >/dev/null || return 1
  done
}
# Ten good answers in a row through this node's own Envoy.
answers() {
  local ip ok=0 path
  ip=$(private_ip)
  for _ in $(seq 100); do
    [ "$(left)" -gt 1 ] || return 1
    ok=$((ok + 1))
    for path in /.well-known/jwks.json /api/v1/posts; do
      [ "$(curl -s -o /dev/null -m 5 -w '%{http_code}' "http://$ip$path")" = 200 ] || ok=0
    done
    [ "$ok" -lt 10 ] || return 0
    sleep 2
  done
  return 1
}
healthy() { apps_ready && edge_settled && answers; }

fetch() { # commit folder
  local status s
  # Only commits on main: a commit of a fork or an open PR is refused.
  status=$(curl -fsS -m 30 --retry 3 "https://api.github.com/repos/$REPO/compare/$1...main" | jq -r .status)
  case $status in
    ahead | identical) ;;
    *) refuse "$1 is not on main ($status)" ;;
  esac
  curl -fsSL -m 120 --retry 3 "https://codeload.github.com/$REPO/tar.gz/$1" | tar -xz -C "$2" --strip-components=1
  cmp -s "$0" "$2/scripts/micro/node.sh" || say "warning: node.sh on this node is not the one of this commit"
  # deploy/micro: the folder's name in commits before deploy/oracle-k3s.
  for values in "$2/deploy/oracle-k3s/values.yaml" "$2/deploy/micro/values.yaml"; do
    [ ! -f "$values" ] || break
  done
  if [ ! -f "$values" ]; then
    say "$1 has no values for these nodes, nothing changed"
    exit 3
  fi
  for s in user board; do
    timeout "$(left)" k3s crictl pull "ghcr.io/paracosmos/mbr-$s:$1" >/dev/null
  done
  say "chart and images ready"
}

# The node is out of the load balancer, so the apps make room for the upgrade,
# which starts them again (as a rollback does).
pause_apps() {
  k scale deployment/user deployment/board --replicas=0 >/dev/null || say "the apps could not be paused"
  sleep 30
}

upgrade() { # commit folder
  helm -n "$NS" upgrade "$NS" "$2/deploy/helm/blueprint" --force-conflicts --timeout 5m \
    -f "$values" -f "$DIR/node.yaml" --set-string image.tag="$1" >"$2/helm.log" 2>&1
}

# The revision to go back to: the last one that was healthy here, not just the
# last one. Without that record, the last one Helm finished.
good_revision() {
  jq -r --arg good "$(cat "$DIR/good" 2>/dev/null || true)" '
    (map(select((.revision | tostring) == $good)) + (map(select(.status == "deployed")) | reverse) + (. | reverse))[0].revision'
}
history() { helm -n "$NS" history "$NS" -o json; }
# Without an answer the record goes, and good_revision takes the last one Helm
# finished: a healthy node must not stay out of service for this.
mark_good() {
  local revision
  for _ in 1 2 3; do
    if revision=$(history | jq -er '.[-1].revision'); then
      echo "$revision" >"$DIR/good"
      return 0
    fi
    sleep 5
  done
  rm -f "$DIR/good"
  say "warning: the healthy revision could not be recorded"
}
# The API server of an overloaded node can be away for a minute or two.
roll_back() { # revision
  local try
  for try in 1 2 3 4; do
    helm -n "$NS" rollback "$NS" "$1" --force-conflicts --timeout 5m >/dev/null 2>&1 && return 0
    [ "$try" -eq 4 ] || sleep 30
  done
  return 1
}

deploy() { # commit
  local before
  exec 9>"$DIR/lock"
  flock -n 9 || refuse "another deploy is running"
  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
  phase 600
  fetch "$1" "$work"

  before=$(history | good_revision)
  remember_edge
  # Helm refuses an upgrade while an interrupted one is pending.
  if history | jq -e '.[-1].status | startswith("pending")' >/dev/null; then
    say "an earlier deploy was interrupted, back to revision $before first"
    roll_back "$before"
  fi
  phase 1800
  pause_apps
  if upgrade "$1" "$work" && healthy; then
    mark_good
    say "deployed $1"
    return 0
  fi

  tail -c 400 "$work/helm.log"
  k get pods --no-headers | cut -c1-90 || true
  say "failed, rolling back to revision $before"
  # Nothing but the rollback itself may stop it.
  remember_edge || true
  phase 1800
  roll_back "$before" || return 1
  healthy || return 1
  mark_good
  say "rolled back"
  return 3
}

# The answer to an HTTP-01 challenge is "<token>.<thumbprint>", so the node
# needs no secret and no token in advance (RFC 8555, section 8.3).
acme() { # thumbprint
  local ip token
  ip=$(private_ip)
  systemctl stop mbr-acme 2>/dev/null || true
  systemd-run --quiet --collect --unit=mbr-acme -p RuntimeMaxSec=1800 -p DynamicUser=yes -p MemoryMax=32M \
    python3 "$RESPONDER" "$ip" 8888 "$1"
  token=check-$RANDOM
  for _ in $(seq 30); do
    if [ "$(curl -s -m 5 "http://$ip:8888/.well-known/acme-challenge/$token")" = "$token.$1" ]; then
      say "answering for $1"
      return 0
    fi
    sleep 2
  done
  echo "the responder does not answer" >&2
  return 1
}

[ $# -eq 2 ] || refuse "usage: node.sh deploy <full commit hash> | acme <thumbprint>"
case $1 in
  deploy) [[ $2 =~ ^[0-9a-f]{40}$ ]] || refuse "not a full commit hash" ;;
  acme) [[ $2 =~ ^[A-Za-z0-9_-]{43}$ ]] || refuse "not a key thumbprint" ;;
  *) refuse "unknown command" ;;
esac
# No `||` or `if` around it: that would switch off `set -e` inside.
"$1" "$2"
