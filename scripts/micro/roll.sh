#!/usr/bin/env bash
# Rolling deploy to the Micro nodes: take a node out of the load balancer,
# deploy on it, put it back, then the next node (docs/deploy-micro.md).
#
#   scripts/micro/roll.sh check [all|1|2]
#   scripts/micro/roll.sh deploy <full commit hash> [all|1|2]
#
# `1` or `2` repairs one node that an earlier deploy left out of service: only
# the other node must serve then.
set -euo pipefail
# shellcheck source=scripts/micro/oci.sh
. "$(dirname "$0")/oci.sh"

action=${1:-} sha=
if [ "$action" = deploy ]; then
  sha=${2:-}
  [[ $sha =~ ^[0-9a-f]{40}$ ]] || fail "not a full commit hash"
  shift
fi
only=${2:-all}
case $action:$only in
  check:all | check:[12] | deploy:all | deploy:[12]) ;;
  *) fail "unknown arguments" ;;
esac

backend() { # ip offline
  oci lb backend update --load-balancer-id "$LB_ID" --backend-set-name rust --backend-name "$1:80" \
    --weight 1 --backup false --drain false --offline "$2" \
    --wait-for-state SUCCEEDED --wait-for-state FAILED 2>/dev/null | succeeded
}
# A backend that is taken out may still report OK, so both are read.
in_service() { # ip
  oci lb backend get --load-balancer-id "$LB_ID" --backend-set-name rust --backend-name "$1:80" |
    jq -e '.data.offline == false' >/dev/null || return 1
  oci lb backend-health get --load-balancer-id "$LB_ID" --backend-set-name rust --backend-name "$1:80" |
    jq -e '.data.status == "OK"' >/dev/null
}
wait_in_service() { # ip
  for _ in $(seq 30); do
    if in_service "$1"; then return 0; fi
    sleep 10
  done
  return 1
}
# Every node except this one must serve.
others_serve() { # number
  local n=0 node
  for node in $NODES; do
    n=$((n + 1))
    [ "$n" = "$1" ] || in_service "${node#*=}" ||
      fail "node $n is not in service, so nothing was changed (docs/deploy-micro.md, Repair)"
  done
}

deploy_node() { # number instance ip
  local code=0
  others_serve "$1"
  log "node $1: out of the load balancer"
  backend "$3" true || fail "node $1: the load balancer did not change"
  run "$2" "sudo /opt/mbr-deploy/node.sh deploy $sha" 4500 || code=$?
  case $code in
    0 | 3) ;;
    *) fail "node $1 failed and stays out of the load balancer (docs/deploy-micro.md, Repair)" ;;
  esac
  backend "$3" false || fail "node $1 could not be put back in the load balancer"
  wait_in_service "$3" || fail "node $1 is not healthy in the load balancer"
  log "node $1: back in the load balancer"
  [ "$code" = 0 ] || fail "node $1 went back to the previous release"
}

others_serve "$only"
if [ "$action" = check ]; then
  log "ready"
  exit 0
fi
n=0
for node in $NODES; do
  n=$((n + 1))
  if [ "$only" = all ] || [ "$only" = "$n" ]; then deploy_node "$n" "${node%%=*}" "${node#*=}"; fi
done
