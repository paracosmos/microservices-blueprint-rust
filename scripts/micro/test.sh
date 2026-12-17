#!/usr/bin/env bash
# Tests of the Micro scripts against fake commands: no cloud, no cluster.
# Linux with jq, openssl, python3 and curl (CI: verify.yml, deploy-config).
# shellcheck disable=SC2016 # the fakes expand their variables themselves
set -euo pipefail
cd "$(dirname "$0")"
HERE=$PWD
T=$(mktemp -d)
trap 'kill $(jobs -p) 2>/dev/null || true; rm -rf "$T"' EXIT
export T
fails=0
check() { # name expected actual
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected [$2], got [$3]"; fails=$((fails + 1)); fi
}
contains() { # name text file
  if grep -qF -- "$2" "$3"; then echo "ok   $1"; else echo "FAIL $1: no [$2] in:"; sed 's/^/     /' "$3"; fails=$((fails + 1)); fi
}
fake() { # path, script on stdin
  mkdir -p "$(dirname "$1")"
  { echo '#!/usr/bin/env bash'; cat; } >"$1"
  chmod +x "$1"
}
code() { local c=0; "$@" >"$T/out" 2>&1 || c=$?; echo $c; }
sha=$(printf 'a%.0s' $(seq 40))

# --- roll.sh and renew-cert.sh: a load balancer kept in files ---
fake "$T/bin/sleep" <<<'exit 0'
fake "$T/bin/oci" <<'E'
opt() { local n=$1; shift; while [ $# -gt 1 ]; do [ "$1" = "$n" ] && { echo "$2"; return; }; shift; done; }
done_() { echo "{\"data\":{\"lifecycle-state\":\"${1:-SUCCEEDED}\"}}"; }
ip=$(opt --backend-name "$@"); ip=${ip%:80}
case "$1 $2 $3" in
  "lb backend update")
    [ ! -e "$T/lb-fails" ] || { done_ FAILED; exit 0; }
    echo "$ip offline=$(opt --offline "$@")" >>"$T/calls"; opt --offline "$@" >"$T/offline-$ip"; done_ ;;
  "lb backend get") echo "{\"data\":{\"offline\":$(cat "$T/offline-$ip")}}" ;;
  "lb backend-health get")
    echo "{\"data\":{\"status\":\"$(cat "$T/health-$ip")\"}}"
    [ ! -e "$T/next-health-$ip" ] || mv "$T/next-health-$ip" "$T/health-$ip" ;;
  "instance-agent command create")
    text=$(opt --content "$@" | jq -r .source.text); to=$(opt --target "$@" | jq -r .instanceId)
    [ ! -e "$T/then-$to" ] || . "$T/then-$to"
    echo "$to: $text" >>"$T/calls"; echo "{\"data\":{\"id\":\"$to\"}}" ;;
  "instance-agent command-execution get")
    : >"$T/asked"
    if [ -s "$T/no-state" ]; then
      read -r line <"$T/no-state"; sed -i.bak 1d "$T/no-state"
      [ "$line" != running ] || { echo '{"data":{"lifecycle-state":"IN_PROGRESS"}}'; exit 0; }
      echo "ServiceError: NotAuthorizedOrNotFound" >&2; exit 1
    fi
    echo "WARNING: a newer CLI is available" >&2
    c=$(cat "$T/exit-$(opt --instance-id "$@")")
    [ ! -e "$T/state" ] || { echo "{\"data\":{\"lifecycle-state\":\"$(cat "$T/state")\",\"content\":{\"exit-code\":$c}}}"; exit 0; }
    echo "{\"data\":{\"lifecycle-state\":\"$([ "$c" = 0 ] && echo SUCCEEDED || echo FAILED)\",\"content\":{\"text\":\"node output\",\"exit-code\":$c}}}" ;;
  "instance-agent command cancel") echo "cancel $(opt --command-id "$@")" >>"$T/calls" ;;
  "lb load-balancer get") echo "{\"data\":$(cat "$T/lb.json")}" ;;
  "lb certificate create")
    [ ! -e "$T/refuse-upload" ] || { done_ FAILED; exit 0; }
    n=$(opt --certificate-name "$@"); cp "$(opt --public-certificate-file "$@")" "$T/cert-$n"; echo "create $n" >>"$T/calls"; done_ ;;
  "lb certificate delete") echo "delete $(opt --certificate-name "$@")" >>"$T/calls"; done_ ;;
  "lb listener update")
    echo "listener ${*:4}" >>"$T/calls"
    opt --ssl-certificate-name "$@" >"$T/current"; done_ ;;
  *) echo "unexpected: $*" >>"$T/calls"; exit 1 ;;
esac
E
export COMPARTMENT_ID=c LB_ID=l NODES="one=10.0.0.1 two=10.0.0.2"
reset() {
  : >"$T/calls"; rm -f "$T"/then-* "$T"/next-* "$T/lb-fails" "$T/state" "$T/no-state" "$T/asked"
  for i in 1 2; do echo false >"$T/offline-10.0.0.$i"; echo OK >"$T/health-10.0.0.$i"; done
  echo 0 >"$T/exit-one"
  echo 0 >"$T/exit-two"
}
roll() { code env PATH="$T/bin:$PATH" "$HERE/roll.sh" "$@"; }
calls() { tr '\n' ';' <"$T/calls"; }
deploy_cmd="sudo /opt/mbr-deploy/node.sh deploy $sha"

reset
check "roll: both nodes" 0 "$(roll deploy "$sha")"
check "roll: one after the other, each out while it changes" \
  "10.0.0.1 offline=true;one: $deploy_cmd;10.0.0.1 offline=false;10.0.0.2 offline=true;two: $deploy_cmd;10.0.0.2 offline=false;" "$(calls)"
reset; echo 3 >"$T/exit-one"
check "roll: rolled back stops the deploy" 1 "$(roll deploy "$sha")"
check "roll: rolled back node serves again, node 2 untouched" "10.0.0.1 offline=true;one: $deploy_cmd;10.0.0.1 offline=false;" "$(calls)"
reset; echo 1 >"$T/exit-one"
check "roll: failed node stops the deploy" 1 "$(roll deploy "$sha")"
check "roll: failed node stays out" "10.0.0.1 offline=true;one: $deploy_cmd;" "$(calls)"
for n in 1 2; do
  reset; echo true >"$T/offline-10.0.0.$n"
  check "roll: node $n out (health still OK), check" 1 "$(roll check)"
  check "roll: node $n out, deploy" 1 "$(roll deploy "$sha")"
  check "roll: node $n out, nothing changed" "" "$(calls)"
  other=$((3 - n)) name=$([ $n = 1 ] && echo one || echo two)
  check "roll: node $n repaired alone" 0 "$(roll deploy "$sha" $n)"
  check "roll: node $n back, node $other untouched" "10.0.0.$n offline=true;$name: $deploy_cmd;10.0.0.$n offline=false;" "$(calls)"
done
reset; echo CRITICAL >"$T/health-10.0.0.2"
check "roll: other node unhealthy" 1 "$(roll deploy "$sha" 1)"
check "roll: other node unhealthy, nothing changed" "" "$(calls)"
reset; echo 'echo CRITICAL >"$T/health-10.0.0.1"' >"$T/then-one"
check "roll: node not healthy after its deploy" 1 "$(roll deploy "$sha" 1)"
contains "roll: says so" "node 1 is not healthy in the load balancer" "$T/out"
reset; echo 'echo CRITICAL >"$T/next-health-10.0.0.1"' >"$T/then-one"
check "roll: node 1 fails right after it is back" 1 "$(roll deploy "$sha")"
check "roll: then node 2 is not taken out" "10.0.0.1 offline=true;one: $deploy_cmd;10.0.0.1 offline=false;" "$(calls)"
reset; touch "$T/lb-fails"
check "roll: load balancer refuses the change" 1 "$(roll deploy "$sha")"
check "roll: then nothing is deployed" "" "$(calls)"
for state in TIMED_OUT CANCELED FAILED; do
  reset; echo $state >"$T/state"
  check "roll: $state with exit code 0 is a failure" "1 10.0.0.1 offline=true;one: $deploy_cmd;" "$(roll deploy "$sha") $(calls)"
done
in_oci() { code env PATH="$T/bin:$PATH" bash -euc ". '$HERE/oci.sh'; $1"; }
reset; echo IN_PROGRESS >"$T/state"
check "run: no answer, the command is cancelled" "1 one: x;cancel one;" "$(in_oci 'run one x -599') $(calls)"
reset; seq 19 >"$T/no-state"
check "run: the state is readable again" "0 one: x;" "$(in_oci 'run one x 60') $(calls)"
reset; { seq 19; echo running; seq 19; } >"$T/no-state"
check "run: only failures in a row count" "0 one: x;" "$(in_oci 'run one x 60') $(calls)"
reset; seq 99 >"$T/no-state"
check "run: the state stays unreadable, the command is cancelled" "1 one: x;cancel one;" "$(in_oci 'run one x 60') $(calls)"
contains "run: says why" "cannot be read: ServiceError: NotAuthorizedOrNotFound" "$T/out"
check "run: gives up after 20 tries" 79 "$(wc -l <"$T/no-state" | tr -d ' ')"
reset; echo IN_PROGRESS >"$T/state"
check "run: cancelled job, the command is cancelled" "130 one: x;cancel one;" "$(in_oci '(until [ -e "$T/asked" ]; do /bin/sleep 0.1; done; kill -TERM $$) & run one x 60') $(calls)"
check "roll: check with both healthy" "0" "$(reset; roll check)"
check "roll: short hash refused" 1 "$(roll deploy abc)"
check "roll: unknown node refused" 1 "$(roll deploy "$sha" 3)"

# --- renew-cert.sh ---
certificate() { # file days: self-signed, prints its LB name
  openssl req -x509 -newkey rsa:2048 -nodes -keyout "$1.key" -out "$1" -days "$2" -subj /CN=test >/dev/null 2>&1
}
real_openssl=$(command -v openssl)
fake "$T/bin/openssl" <<E
[ "\$1" = s_client ] || exec $real_openssl "\$@"
cat "\$T/cert-\$([ -e "\$T/stuck" ] && echo old || cat "\$T/current")"
E
fake "$T/bin/curl" <<'E'
for url; do :; done
case $url in
  */acme-challenge/*) [ -e "$T/no-answer" ] || printf '%s.%s' "${url##*/}" "$(cat "$T/print")" ;;
esac
E
fake "$T/bin/lego" <<'E'
p=; args=$*; while [ $# -gt 1 ]; do [ "$1" = --path ] && p=$2; shift; done
echo "lego $args" | sed "s#$p#P#" >>"$T/lego"
case $args in
  "accounts recover"*) read -r a && [ "$a" = y ] || { echo "Could not read from the console"; exit 1; } ;;
  "accounts register"*) mkdir -p "$p/accounts/s/a"; cp "$T/account.key" "$p/accounts/s/a/a.key" ;;
  run*) mkdir -p "$p/certificates"; cp "$T/new" "$p/certificates/lb.crt"; cp "$T/new.key" "$p/certificates/lb.key" ;;
  *) exit 1 ;;
esac
E
certificate "$T/cert-old" 90
certificate "$T/new" 90
certificate "$T/cert-soon" 20
new=go-to-work-$(openssl x509 -in "$T/new" -noout -serial | tail -c 13 | tr 'A-F' 'a-f')
# Key and thumbprint computed independently with Python's hashlib.
openssl ecparam -name prime256v1 -genkey -noout -out "$T/account.key"
jwk_print() {
  openssl pkey -in "$1" -pubout -outform DER | python3 -c '
import base64, hashlib, json, sys
point = sys.stdin.buffer.read().split(b"\x00\x04", 1)[1]
half = len(point) // 2
b64 = lambda b: base64.urlsafe_b64encode(b).rstrip(b"=").decode()
key = {"crv": f"P-{half * 8}", "kty": "EC", "x": b64(point[:half]), "y": b64(point[half:])}
print(b64(hashlib.sha256(json.dumps(key, separators=(",", ":"), sort_keys=True).encode()).digest()))'
}
jwk_print "$T/account.key" >"$T/print"
cert_reset() {
  reset; : >"$T/lego"; echo old >"$T/current"; rm -f "$T/stuck" "$T/no-answer" "$T/refuse-upload"
  jq -n '{listeners:{https:{"default-backend-set-name":"rust",port:443,protocol:"HTTP","rule-set-names":["r"],"routing-policy-name":"acme",
    "hostname-names":null,"path-route-set-name":null,"connection-configuration":{"idle-timeout":60},
    "ssl-configuration":{"certificate-name":"old",protocols:["TLSv1.2"],"cipher-suite-name":"s","verify-peer-certificate":false,
      "verify-depth":1,"has-session-resumption":null,"server-order-preference":"ENABLED"}}},
    certificates:{old:{},"go-to-work-older":{}}}' >"$T/lb.json"
}
renew() { code env PATH="$T/bin:$PATH" ACME_ACCOUNT_KEY_FILE="$T/account.key" "$HERE/renew-cert.sh" "$@"; }
acme_cmd="sudo /opt/mbr-deploy/node.sh acme $(cat "$T/print")"
listener() { # certificate: the whole change that is expected
  echo "listener --force --load-balancer-id l --listener-name https --ssl-certificate-name $1 --default-backend-set-name rust" \
    '--port 443 --protocol HTTP --rule-set-names ["r"] --routing-policy-name acme --connection-configuration-idle-timeout 60' \
    '--protocols ["TLSv1.2"] --cipher-suite-name s --server-order-preference ENABLED --ssl-verify-depth 1' \
    '--ssl-verify-peer-certificate false --wait-for-state SUCCEEDED --wait-for-state FAILED'
}

cert_reset
check "cert: due, 90 days left" "0 false" "$(renew due) $(cat "$T/out")"
echo soon >"$T/current"
check "cert: due, 20 days left" "0 true" "$(renew due) $(cat "$T/out")"
echo missing >"$T/current"
check "cert: due fails without an answer" 1 "$(renew due)"
cert_reset
check "cert: staging" 0 "$(renew staging)"
check "cert: staging asks the nodes, changes nothing" "one: $acme_cmd;two: $acme_cmd;" "$(calls)"
check "cert: staging server only" 0 "$(grep -c -v letsencrypt-staging "$T/lego" || true)"
openssl ecparam -name secp384r1 -genkey -noout -out "$T/account.key"
jwk_print "$T/account.key" >"$T/print"
acme_cmd="sudo /opt/mbr-deploy/node.sh acme $(cat "$T/print")"
cert_reset
check "cert: renew with a P-384 account key" 0 "$(renew renew)"
check "cert: renew keeps the listener settings, then removes the older certificate" \
  "one: $acme_cmd;two: $acme_cmd;create $new;$(listener "$new");delete go-to-work-older;" "$(calls)"
cert_reset; touch "$T/no-answer"
check "cert: no answer to the challenge" 1 "$(renew renew)"
check "cert: no answer, Let's Encrypt not asked" 0 "$(grep -c '^lego run' "$T/lego" || true)"
cert_reset; echo 1 >"$T/exit-two"
check "cert: a node fails" 1 "$(renew renew)"
check "cert: a node fails, Let's Encrypt not asked" 0 "$(grep -c '^lego run' "$T/lego" || true)"
cert_reset; touch "$T/refuse-upload"
check "cert: upload refused" 1 "$(renew renew)"
check "cert: upload refused, listener untouched" old "$(cat "$T/current")"
cert_reset; touch "$T/stuck"
check "cert: new certificate not served" 1 "$(renew renew)"
check "cert: the old one is back" old "$(cat "$T/current")"
contains "cert: with the settings it had" "$(listener old)" "$T/calls"
check "cert: the key of the account never reaches a log" 0 "$(cat "$T/out" "$T/calls" "$T/lego" | grep -c PRIVATE || true)"

# --- node.sh: a cluster kept in files ---
N=$T/node
mkdir -p "$N/bin"
cp node.sh "$N/"
echo '{}' >"$N/node.yaml"
fake "$N/bin/sleep" <<<'exit 0'
fake "$N/bin/flock" <<<'[ ! -e "$T/locked" ]'
fake "$N/bin/systemctl" <<<'exit 0'
fake "$N/bin/systemd-run" <<'E'
echo "systemd-run $*" >>"$T/calls"
[ -e "$T/no-responder" ] || echo "${@: -1}" >"$T/responder"
E
fake "$N/bin/timeout" <<<'shift; exec "$@"'
fake "$N/bin/hostname" <<<'echo "10.0.0.9 10.42.0.1"'
fake "$N/bin/curl" <<'E'
for url; do :; done
case $url in
  *api.github.com*) echo "{\"status\":\"$(cat "$T/compare")\"}" ;;
  *codeload*) tar -cz -C "$T/repo" x ;;
  */acme-challenge/*) [ ! -e "$T/responder" ] || printf '%s.%s' "${url##*/}" "$(cat "$T/responder")" ;;
  */api/v1/posts) echo posts >>"$T/edge-requests"; [ -e "$T/edge-noposts-$(cat "$T/revision")" ] && echo 503 || echo 200 ;;
  *) [ -e "$T/edge-down-$(cat "$T/revision")" ] && echo 503 || echo 200 ;;
esac
E
fake "$N/bin/helm" <<'E'
echo "helm $3 ${5:-}" | sed "s#$T##" >>"$T/calls"
[ "$3" != upgrade ] || printf '%s\n' "$*" | grep -oE 'deploy/[a-z0-9-]+/values.yaml' >"$T/values"
case "$GOGC $*" in "50 "*" --qps 5 --burst-limit 10") ;; *) echo "helm at full speed: $*" >>"$T/calls" ;; esac
case $3 in
  history) [ ! -e "$T/no-history-$(cat "$T/revision")" ] || exit 1; jq -c --argjson r "$(cat "$T/revision")" '. + (if $r > .[-1].revision then [{revision:$r,status:"deployed"}] else [] end)' "$T/history"; exit ;;
  upgrade) echo 8 >"$T/revision" ;;
  rollback)
    [ ! -s "$T/api-down" ] || { sed -i.bak 1d "$T/api-down"; exit 1; }
    echo 9 >"$T/revision" ;;
esac
[ ! -e "$T/edge-changes" ] || echo $(($(cat "$T/generation") + 1)) >"$T/generation"
E
# The Envoy pod template follows the generation after `lag` reads.
fake "$N/bin/k3s" <<'E'
[ "$1" = kubectl ] || { echo "$*" >>"$T/calls"; exit 0; }
args=$*
case $args in
  *"rollout status deployment/envoy-"*) echo "envoy rollout, template $(cat "$T/template")" >>"$T/calls" ;;
  *"rollout status deployment/"*) [ ! -e "$T/apps-down-$(cat "$T/revision")" ] ;;
  *"get deployment -l"*) echo deployment/envoy-blueprint ;;
  *"get deployment/envoy-blueprint"*)
    if [ "$(cat "$T/generation")" != "$(cat "$T/template")" ] && [ ! -e "$T/no-restart" ]; then
      lag=$(cat "$T/lag"); if [ "$lag" = 0 ]; then cp "$T/generation" "$T/template"; else echo $((lag - 1)) >"$T/lag"; fi
    fi
    echo "{\"spec\":{\"template\":$(cat "$T/template")}}" ;;
  *"scale deployment/user deployment/board --replicas=0"*) echo "pause" >>"$T/calls" ;;
  *"get gateway blueprint -o json"*)
    seen=$(cat "$T/programmed"); echo $((seen + 1)) >"$T/programmed"
    echo "{\"metadata\":{\"generation\":2},\"status\":{\"conditions\":[{\"type\":\"Programmed\",\"status\":\"True\",\"observedGeneration\":$([ "$seen" -lt 3 ] && echo 1 || echo 2)}]}}" ;;
  *"get gateway blueprint"*) echo "g/1 " ;;
  *"get envoyproxy blueprint"*) echo "p/$(cat "$T/generation") " ;;
  *) ;;
esac
E
mkdir -p "$T/repo/x/scripts/micro"
cp node.sh "$T/repo/x/scripts/micro/"
values_in() { # folder under deploy/, or nothing
  rm -rf "$T/repo/x/deploy"; [ $# -eq 0 ] || { mkdir -p "$T/repo/x/deploy/$1"; echo '{}' >"$T/repo/x/deploy/$1/values.yaml"; }
}
values_in oracle-k3s
node_reset() {
  : >"$T/calls"; rm -f "$T/api-down" "$T"/edge-* "$T"/apps-down-* "$T/no-restart" "$T/locked" "$T/responder" "$T/no-responder" "$T"/no-history-* "$N/good"
  echo '[{"revision":6,"status":"superseded"},{"revision":7,"status":"deployed"}]' >"$T/history"; echo 0 >"$T/programmed"
  echo 7 >"$T/revision"; echo 1 >"$T/generation"; echo 1 >"$T/template"; echo 0 >"$T/lag"; echo ahead >"$T/compare"
}
node() { code "$N/node.sh" "$@"; }
last_rollout() { grep 'envoy rollout' "$T/calls" | tail -1; }

node_reset
check "node: deploy" 0 "$(node deploy "$sha")"
contains "node: images of this commit" "crictl pull ghcr.io/paracosmos/mbr-user:$sha" "$T/calls"
check "node: the apps pause before the upgrade" "pause;helm upgrade" "$(grep -oE '^pause|helm upgrade' "$T/calls" | tr '\n' ';' | sed 's/;$//')"
check "node: Helm never at full speed" 0 "$(grep -c 'full speed' "$T/calls" || true)"
check "node: no rollback" 0 "$(grep -c rollback "$T/calls" || true)"
check "node: ten good answers in a row" 10 "$(wc -l <"$T/edge-requests" | tr -d ' ')"
check "node: this revision is the good one now" 8 "$(cat "$N/good")"
check "node: values of this deploy target" deploy/oracle-k3s/values.yaml "$(cat "$T/values")"
node_reset; values_in micro
check "node: a commit with the folder's old name" "0 deploy/micro/values.yaml" "$(node deploy "$sha") $(cat "$T/values")"
node_reset; values_in
check "node: a commit without values changes nothing" "3 " "$(node deploy "$sha") $(calls)"
values_in oracle-k3s
node_reset; touch "$T/locked"
check "node: another deploy is running" "2 " "$(node deploy "$sha") $(calls)"
node_reset; touch "$T/edge-changes"; echo 12 >"$T/lag"
check "node: only the EnvoyProxy changes, Envoy restarts late" 0 "$(node deploy "$sha")"
check "node: waits for the new Envoy" "envoy rollout, template 2" "$(last_rollout)"
check "node: waits until the Gateway is programmed" 4 "$(cat "$T/programmed")"
node_reset; touch "$T/edge-changes" "$T/no-restart"
check "node: Envoy settings without a new pod" 0 "$(node deploy "$sha")"
contains "node: says so" "its pod did not" "$T/out"
node_reset; touch "$T/apps-down-8"
check "node: app does not start, rolled back" 3 "$(node deploy "$sha")"
contains "node: to the revision before" "helm rollback 7" "$T/calls"
node_reset; touch "$T/edge-noposts-8"
check "node: board does not answer, rolled back" 3 "$(node deploy "$sha")"
node_reset; touch "$T/apps-down-8"; echo 6 >"$N/good"
check "node: rolled back" 3 "$(node deploy "$sha")"
contains "node: to the last healthy revision, not the last one" "helm rollback 6" "$T/calls"
check "node: which is the good one again" 9 "$(cat "$N/good")"
node_reset; echo '[{"revision":6,"status":"deployed"},{"revision":7,"status":"pending-upgrade"}]' >"$T/history"
check "node: interrupted deploy" 0 "$(node deploy "$sha")"
check "node: is rolled back before the upgrade" "helm rollback 6;helm upgrade" \
  "$(grep -oE 'helm (rollback 6|upgrade)' "$T/calls" | tr '\n' ';' | sed 's/;$//')"
node_reset; echo '[{"revision":6,"status":"deployed"},{"revision":7,"status":"pending-upgrade"}]' >"$T/history"
touch "$T/edge-changes"; echo 12 >"$T/lag"
check "node: interrupted deploy changed Envoy, waits for it" "0 envoy rollout, template 3" "$(node deploy "$sha") $(last_rollout)"
node_reset; touch "$T/no-history-8"; echo 6 >"$N/good"
check "node: healthy without a record of it" "0 no" "$(node deploy "$sha") $([ -e "$N/good" ] && echo yes || echo no)"
node_reset; touch "$T/edge-down-8"
check "node: no answer through Envoy, rolled back" 3 "$(node deploy "$sha")"
node_reset; touch "$T/edge-changes" "$T/edge-down-8"; echo 5 >"$T/lag"
check "node: rollback waits for Envoy too" "3 envoy rollout, template 3" "$(node deploy "$sha") $(last_rollout)"
node_reset; touch "$T/edge-down-8" "$T/edge-down-9"
check "node: still broken after the rollback" 1 "$(node deploy "$sha")"
node_reset; touch "$T/edge-down-8"; printf 'x\nx\nx\n' >"$T/api-down"
check "node: rollback again while the API server is away" 3 "$(node deploy "$sha")"
node_reset; touch "$T/edge-down-8"; printf 'x\nx\nx\nx\n' >"$T/api-down"
check "node: gives up after four tries" "1 4" "$(node deploy "$sha") $(grep -c rollback "$T/calls")"
node_reset; echo diverged >"$T/compare"
check "node: commit that is not on main" 2 "$(node deploy "$sha")"
check "node: not on main, nothing changed" "" "$(calls)"
check "node: short hash" 2 "$(node deploy abc)"
check "node: extra argument" 2 "$(node deploy "$sha" x)"
check "node: unknown command" 2 "$(node shell "$sha")"
check "node: bad thumbprint" 2 "$(node acme 'x y')"
print=$(printf 'p%.0s' $(seq 43))
node_reset
check "node: acme" 0 "$(node acme "$print")"
contains "node: the responder runs without rights, for 30 minutes" \
  "RuntimeMaxSec=1800 -p DynamicUser=yes -p MemoryMax=32M python3 /usr/local/lib/mbr/acme-responder.py 10.0.0.9 8888 $print" "$T/calls"
node_reset; touch "$T/no-responder"
check "node: acme without an answer" 1 "$(node acme "$print")"
fake "$N/bin/k3s" <<'E'
[ "$1" = kubectl ]
E
node_reset
check "node: image missing, stops before Helm" "1 0" "$(node deploy "$sha") $(grep -c upgrade "$T/calls" || true)"

# --- acme-responder.py ---
python3 acme-responder.py 127.0.0.1 18888 THUMB 2>/dev/null &
for _ in $(seq 50); do curl -s -o /dev/null http://127.0.0.1:18888/ && break; sleep 0.1; done
get() { curl -s --path-as-is -w ' %{http_code}' "http://127.0.0.1:18888$1"; }
base=/.well-known/acme-challenge
check "responder: token" "abc_-9.THUMB 200" "$(get $base/abc_-9)"
for bad in "$base/" "$base/a.b" "$base/a/b" "$base/../x" "$base/a?b=c" "/" "$base/$(printf 'a%.0s' $(seq 129))"; do
  check "responder: 404 for ${bad:0:45}" " 404" "$(get "$bad")"
done

if [ "$fails" -gt 0 ]; then echo "$fails failed"; exit 1; fi
echo "all passed"
