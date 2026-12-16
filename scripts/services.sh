#!/usr/bin/env sh
# Prints the services the Helm chart declares (the keys under `services:` in
# its values.yaml), one a line. Needs only awk, not helm or yq.
#
#   scripts/services.sh
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
awk '/^[^ #]/ { on = /^services:/ }
  on && /^  [A-Za-z0-9_-]+:/ { sub(/:.*/, ""); sub(/^ +/, ""); print; n++ }
  END { if (!n) { print "no services in " FILENAME > "/dev/stderr"; exit 1 } }' \
  "$root"/deploy/helm/*/values.yaml
