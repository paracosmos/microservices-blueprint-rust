#!/usr/bin/env sh
# Generates two services from templates/service into this checkout and checks
# that they build, pass their tests and every deployment check, that the
# generator refuses bad input without changing anything, and that no
# third-party crate version moved. Changes the checkout: run it in CI or in
# a throwaway copy. Needs cargo, helm, docker (scripts/envoy/test-limits.sh).
#
#   scripts/ci/check-service-template.sh
set -eu

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fails=0
check() { # name expected actual
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected $2, got $3"; fails=$((fails + 1)); fi
}

# name and version of every crates.io package in Cargo.lock
registry() {
  awk '/^name = / { name = $3 } /^version = / { version = $3 }
    /^source = "registry\+/ { print name, version }' Cargo.lock | sort
}
# every file the generator may touch
tree() {
  find services migrations deploy scripts templates .github Cargo.toml -type f | sort | xargs cksum
}

registry > "$tmp/before"
scripts/new-service.sh widget 8084
scripts/new-service.sh abcdefghijklmnopqrst 8085

tree > "$tmp/tree"
# shellcheck disable=SC2086 # $args is two words on purpose
for args in "widget 8086" "posts 8086" "public 8086" "Bad-Name 8086" "gadget 8083" "gadget 08083" "gadget 80"; do
  status=0; scripts/new-service.sh $args > /dev/null 2>&1 || status=$?
  check "refuses $args" 2 "$status"
  tree > "$tmp/after"
  check "refusing $args changes nothing" same "$(cmp -s "$tmp/tree" "$tmp/after" && echo same || echo changed)"
done

for script in check-services check-core check-edge check-env; do
  status=0; "scripts/ci/$script.sh" > "$tmp/out" 2>&1 || status=$?
  [ "$status" -eq 0 ] || cat "$tmp/out"
  check "$script" 0 "$status"
done

# The audit table is the one user has (crates/core-db/src/audit.rs reads both).
for dialect in postgresql mysql sqlite; do
  awk '/^-- What administrators changed/,0' "templates/service/migrations/$dialect/V1__init.sql" > "$tmp/template.sql"
  {
    awk '/^-- What administrators changed/,0' "migrations/user/$dialect/V11__admin_audit_log.sql"
    echo
    cat "migrations/user/$dialect/V14__audit_target_id_index.sql"
  } > "$tmp/user.sql"
  check "$dialect admin_audit_log as in user" same "$(cmp -s "$tmp/template.sql" "$tmp/user.sql" && echo same || echo different)"
done

chart=deploy/helm/blueprint
deployments() { awk '/^kind: Deployment/ { d = 1 } d && /^  name: / { print $2; d = 0 }'; }
helm template blueprint "$chart" | deployments > "$tmp/local"
helm template blueprint "$chart" -f deploy/oracle-k3s/values.yaml | deployments > "$tmp/micro"
check "the chart deploys widget" yes "$(grep -qx widget "$tmp/local" && echo yes || echo no)"
check "the Micro nodes do not" no "$(grep -qx widget "$tmp/micro" && echo yes || echo no)"

status=0; scripts/envoy/test-limits.sh > "$tmp/out" 2>&1 || status=$?
[ "$status" -eq 0 ] || cat "$tmp/out"
check "static edge routes" 0 "$status"

packages="-p widget-contracts -p widget-domain -p widget-application -p widget-adapters -p widget-app"
packages="$packages -p abcdefghijklmnopqrst-contracts -p abcdefghijklmnopqrst-domain -p abcdefghijklmnopqrst-application"
packages="$packages -p abcdefghijklmnopqrst-adapters -p abcdefghijklmnopqrst-app"
# The new path crates change Cargo.lock, so --locked cannot be used here.
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
# shellcheck disable=SC2086 # one word per package flag
cargo test $packages

registry > "$tmp/after"
check "no crates.io version moved" same "$(cmp -s "$tmp/before" "$tmp/after" && echo same || echo changed)"

[ "$fails" -eq 0 ] || { echo "$fails failed"; exit 1; }
echo "all passed"
