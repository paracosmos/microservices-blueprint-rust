# shellcheck shell=bash
# Shared by roll.sh and renew-cert.sh: the nodes behind the load balancer and
# commands on them (OCI Run Command). Needs the OCI CLI with credentials,
# COMPARTMENT_ID, LB_ID and NODES="<instance id>=<private ip> ...".
export PYTHONWARNINGS=ignore SUPPRESS_LABEL_WARNING=True
: "${COMPARTMENT_ID:?}" "${LB_ID:?}" "${NODES:?}"

log() { echo "$(date -u +%T) $*"; }
fail() { echo "::error::$*" >&2; exit 1; }
# Reads the result of a load balancer change that was waited for.
succeeded() { jq -e '.data["lifecycle-state"] == "SUCCEEDED"' >/dev/null; }

# A command without an answer is cancelled: it must not start later, on a node
# that serves again. Best effort, a command that already runs may go on.
command_id=
cancel_command() {
  [ -n "$command_id" ] || return 0
  log "cancelling the command on the node"
  oci instance-agent command cancel --force --command-id "$command_id" >/dev/null 2>&1 || log "it could not be cancelled"
  command_id=
}
trap 'trap "" INT TERM; cancel_command; exit 130' INT TERM

# Runs a command on a node and returns its exit code. The agent asks for work
# every few minutes, so a command starts late: `limit` is the time on the
# node, the wait here is 10 minutes longer. When the state cannot be read for
# about 5 minutes (a missing permission, for example), it gives up.
run() { # instance command limit
  local out state code why errors=0 started=$SECONDS
  why=$(mktemp)
  command_id=$(oci instance-agent command create --compartment-id "$COMPARTMENT_ID" --timeout-in-seconds "$3" \
    --target "$(jq -nc --arg i "$1" '{instanceId:$i}')" \
    --content "$(jq -nc --arg t "$2" '{source:{sourceType:"TEXT",text:$t},output:{outputType:"TEXT"}}')" | jq -r .data.id)
  [ -n "$command_id" ] || { echo "the command was not accepted"; return 1; }
  while [ $((SECONDS - started)) -lt $(($3 + 600)) ]; do
    sleep 15 & # in the background, so that a signal is handled at once
    wait $! || true
    if ! out=$(oci instance-agent command-execution get --command-id "$command_id" --instance-id "$1" 2>"$why" | jq -ce .data); then
      errors=$((errors + 1))
      [ $errors -lt 20 ] && continue
      echo "the state of the command cannot be read: $(tr -s ' \n' ' ' <"$why" | cut -c1-600)"
      cancel_command
      return 1
    fi
    errors=0
    state=$(jq -r '.["lifecycle-state"]' <<<"$out")
    case $state in
      SUCCEEDED | FAILED | TIMED_OUT | CANCELED) ;;
      *) continue ;;
    esac
    command_id=
    log "$state after $((SECONDS - started)) s"
    jq -r '.content.text // .content.message // "no output"' <<<"$out"
    code=$(jq -r '.content["exit-code"] // 1' <<<"$out")
    [ "$state" = SUCCEEDED ] || [ "$code" != 0 ] || code=1
    return "$code"
  done
  echo "no answer from the node"
  cancel_command
  return 1
}
