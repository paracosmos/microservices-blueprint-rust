#!/usr/bin/env bash
# Creates or updates the SLO alarms of the Micro nodes and their Notifications topic (docs/observability.md).
# Needs the OCI CLI with credentials, COMPARTMENT_ID and LB_ID; ALERT_EMAIL adds a mail subscription.
set -euo pipefail
export PYTHONWARNINGS=ignore SUPPRESS_LABEL_WARNING=True
: "${COMPARTMENT_ID:?}" "${LB_ID:?}"
TOPIC=mbr-alerts

log() { echo "$(date -u +%T) $*"; }

topic=$(oci ons topic list --compartment-id "$COMPARTMENT_ID" --all |
  jq -r --arg n "$TOPIC" '[.data[]? | select(.name == $n and ."lifecycle-state" == "ACTIVE")][0]."topic-id" // empty')
if [ -z "$topic" ]; then
  topic=$(oci ons topic create --compartment-id "$COMPARTMENT_ID" --name "$TOPIC" \
    --description "SLO alarms of the Micro nodes" | jq -r '.data."topic-id"')
  log "topic $TOPIC created"
fi

if [ -n "${ALERT_EMAIL:-}" ]; then
  if oci ons subscription list --compartment-id "$COMPARTMENT_ID" --topic-id "$topic" --all |
    jq -e --arg e "$ALERT_EMAIL" '[.data[]? | select(.endpoint == $e and ."lifecycle-state" != "DELETED")] | length > 0' >/dev/null; then
    log "mail subscription exists"
  else
    oci ons subscription create --compartment-id "$COMPARTMENT_ID" --topic-id "$topic" \
      --protocol EMAIL --subscription-endpoint "$ALERT_EMAIL" >/dev/null
    log "mail subscription created; confirm it from the mail"
  fi
fi

# r: what the HTTPS listener answered clients, b: the backend set of both nodes; one series each.
r() { printf '%s[%s]{resourceId = "%s", lbComponent = "Listener", listenerName = "https"}.grouping()' "$1" "$2" "$LB_ID"; }
b() { printf '%s[%s]{resourceId = "%s", backendSetName = "rust"}.grouping()' "$1" "$2" "$LB_ID"; }

# The minimum error count keeps a few errors in little traffic from paging.
alarm() { # name severity pending query body
  local id
  id=$(oci monitoring alarm list --compartment-id "$COMPARTMENT_ID" --display-name "$1" --all |
    jq -r '[.data[]? | select(."lifecycle-state" == "ACTIVE")][0].id // empty')
  local args=(--display-name "$1" --severity "$2" --pending-duration "$3" --query-text "$4" --body "$5"
    --namespace oci_lbaas --metric-compartment-id "$COMPARTMENT_ID" --resolution 1m
    --destinations "[\"$topic\"]" --is-enabled true --repeat-notification-duration PT4H)
  if [ -n "$id" ]; then
    oci monitoring alarm update --alarm-id "$id" "${args[@]}" --force >/dev/null
    log "alarm $1 updated"
  else
    oci monitoring alarm create --compartment-id "$COMPARTMENT_ID" "${args[@]}" >/dev/null
    log "alarm $1 created"
  fi
}

alarm mbr-availability-fast CRITICAL PT1M \
  "$(r HttpResponses5xx 1h).sum() / $(r HttpResponses 1h).sum() > 0.072 && $(r HttpResponses5xx 1h).sum() >= 5" \
  "More than 7.2% of the responses in the last hour were 5xx: the 30-day error budget of the 99.5% availability SLO burns 14.4 times too fast."
alarm mbr-availability-slow WARNING PT1M \
  "$(r HttpResponses5xx 6h).sum() / $(r HttpResponses 6h).sum() > 0.03 && $(r HttpResponses5xx 6h).sum() >= 10" \
  "More than 3% of the responses in the last 6 hours were 5xx: the 30-day error budget of the 99.5% availability SLO burns 6 times too fast."
alarm mbr-latency WARNING PT10M \
  "$(b ResponseTimeHttpHeader 15m).mean() > 1000" \
  "The average response time of the nodes was over 1 s for the last 15 minutes."
# Both nodes failing the health check: little traffic may not reach the error minimum.
alarm mbr-no-backend CRITICAL PT3M \
  "$(b UnHealthyBackendServers 1m).max() >= 2" \
  "Both nodes fail the load balancer's health check."
