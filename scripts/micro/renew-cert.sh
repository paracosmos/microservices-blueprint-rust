#!/usr/bin/env bash
# Let's Encrypt certificate of the load balancer (docs/deploy-micro.md).
#
#   scripts/micro/renew-cert.sh due        prints true with 30 days or less left
#   scripts/micro/renew-cert.sh staging    everything up to a certificate of the
#                                          test server; the listener stays
#   scripts/micro/renew-cert.sh renew      new certificate, then on the listener
#
# Needs lego, openssl and, except for `due`, what oci.sh needs. `renew` also
# needs ACME_ACCOUNT_KEY_FILE, the key of a registered account; `staging`
# makes a throwaway account.
set -euo pipefail
umask 077
DOMAINS=(api.go-to.work api-rs.go-to.work api-kt.go-to.work)
PREFIX=go-to-work-
LISTENER=https

served() { # domain: the certificate it answers with
  openssl s_client -connect "$1:443" -servername "$1" </dev/null 2>/dev/null | openssl x509
}

mode=${1:-}
if [ "$mode" = due ]; then
  pem=$(served "${DOMAINS[0]}")
  if openssl x509 -noout -checkend $((30 * 86400)) <<<"$pem" >/dev/null; then echo false; else echo true; fi
  exit 0
fi

# shellcheck source=scripts/micro/oci.sh
. "$(dirname "$0")/oci.sh"
case $mode in
  staging) server=letsencrypt-staging key= ;;
  renew) server=letsencrypt key=${ACME_ACCOUNT_KEY_FILE:?} ;;
  *) fail "unknown arguments" ;;
esac
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

base64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
# RFC 7638 thumbprint of an EC key, P-256 or P-384: the last bytes of the
# public key are the coordinates x and y.
thumbprint() { # private key file
  local size curve public=$work/public.der
  openssl pkey -in "$1" -pubout -outform DER >"$public"
  case $(wc -c <"$public" | tr -d ' ') in
    91) size=32 curve=P-256 ;;
    120) size=48 curve=P-384 ;;
    *) fail "the account key is not EC P-256 or P-384" ;;
  esac
  printf '{"crv":"%s","kty":"EC","x":"%s","y":"%s"}' "$curve" \
    "$(tail -c $((2 * size)) "$public" | head -c "$size" | base64url)" \
    "$(tail -c "$size" "$public" | base64url)" | openssl dgst -sha256 -binary | base64url
}

# A failed validation counts against the limits of Let's Encrypt, so it is
# asked only after every domain answered ten times in a row.
challenge_answered() { # thumbprint
  local ok=0 domain token
  for _ in $(seq 60); do
    ok=$((ok + 1))
    for domain in "${DOMAINS[@]}"; do
      token=probe-$RANDOM
      [ "$(curl -sL -m 10 "http://$domain/.well-known/acme-challenge/$token")" = "$token.$1" ] || ok=0
    done
    [ "$ok" -lt 10 ] || return 0
    sleep 3
  done
  return 1
}

# The update replaces the listener, so every setting it has is passed again.
use_certificate() { # listener json, certificate name
  local args=() arg
  while IFS= read -r arg; do args+=("$arg"); done < <(jq -r '
    . as $l | .["ssl-configuration"] as $s
    | [["--default-backend-set-name", $l["default-backend-set-name"]], ["--port", $l.port], ["--protocol", $l.protocol],
       ["--rule-set-names", $l["rule-set-names"]], ["--hostname-names", $l["hostname-names"]],
       ["--routing-policy-name", $l["routing-policy-name"]], ["--path-route-set-name", $l["path-route-set-name"]],
       ["--connection-configuration-idle-timeout", $l["connection-configuration"]["idle-timeout"]],
       ["--protocols", $s.protocols], ["--cipher-suite-name", $s["cipher-suite-name"]],
       ["--server-order-preference", $s["server-order-preference"]], ["--ssl-session-resumption", $s["has-session-resumption"]],
       ["--ssl-verify-depth", $s["verify-depth"]], ["--ssl-verify-peer-certificate", $s["verify-peer-certificate"]]]
    | .[] | select(.[1] != null) | .[0], (.[1] | if type == "string" then . else tojson end)' <<<"$1")
  oci lb listener update --force --load-balancer-id "$LB_ID" --listener-name "$LISTENER" --ssl-certificate-name "$2" \
    "${args[@]}" --wait-for-state SUCCEEDED --wait-for-state FAILED 2>/dev/null | succeeded
}
# Every domain answers with the certificate of this serial, and curl trusts it.
serves() { # serial
  local domain
  for domain in "${DOMAINS[@]}"; do
    [ "$(served "$domain" | openssl x509 -noout -serial)" = "$1" ] || return 1
    curl -fs -o /dev/null -m 20 "https://$domain/.well-known/jwks.json" || return 1
  done
}
wait_serves() { # serial
  for _ in $(seq 20); do
    if serves "$1"; then return 0; fi
    sleep 6
  done
  return 1
}

if [ "$mode" = renew ]; then
  lego accounts recover --server $server --path "$work/lego" --private-key "$key" <<<y # it asks to proceed
else
  lego accounts register --accept-tos --server $server --path "$work/lego"
  key=$(find "$work/lego/accounts" -name '*.key')
fi
print=$(thumbprint "$key")
for node in $NODES; do
  run "${node%%=*}" "sudo /opt/mbr-deploy/node.sh acme $print" 120 || fail "a node does not answer challenges"
done
challenge_answered "$print" || fail "the domains do not answer the challenge: Let's Encrypt was not asked"

domains=()
for domain in "${DOMAINS[@]}"; do domains+=(-d "$domain"); done
lego run --accept-tos --server $server --path "$work/lego" --cert.name lb --key-type RSA2048 \
  --http --http.stateless "${domains[@]}"
crt=$work/lego/certificates/lb.crt
openssl x509 -in "$crt" -noout -issuer -enddate
if [ "$mode" = staging ]; then
  log "test certificate issued, the listener is unchanged"
  exit 0
fi

serial=$(openssl x509 -in "$crt" -noout -serial)
name=$PREFIX$(printf %s "$serial" | tail -c 12 | tr 'A-F' 'a-f')
lb=$(oci lb load-balancer get --load-balancer-id "$LB_ID" | jq -c .data)
listener=$(jq -ce --arg l "$LISTENER" '.listeners[$l]' <<<"$lb")
old=$(jq -r '.["ssl-configuration"]["certificate-name"]' <<<"$listener")
oci lb certificate create --load-balancer-id "$LB_ID" --certificate-name "$name" \
  --public-certificate-file "$crt" --private-key-file "$work/lego/certificates/lb.key" \
  --wait-for-state SUCCEEDED --wait-for-state FAILED 2>/dev/null | succeeded ||
  fail "the load balancer refused the certificate: $old stays"

if ! use_certificate "$listener" "$name" || ! wait_serves "$serial"; then
  use_certificate "$listener" "$old" || fail "$name does not work and $old could not be put back"
  fail "$name does not work: $old is back"
fi
log "the load balancer now uses $name"

# The previous certificate stays for a rollback; older ones of this script go.
for c in $(jq -r --arg p "$PREFIX" '.certificates | keys[] | select(startswith($p))' <<<"$lb"); do
  [ "$c" != "$old" ] || continue
  oci lb certificate delete --force --load-balancer-id "$LB_ID" --certificate-name "$c" \
    --wait-for-state SUCCEEDED --wait-for-state FAILED 2>/dev/null | succeeded || log "could not delete $c"
done
