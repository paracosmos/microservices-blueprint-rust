#!/usr/bin/env sh
# Prints the name of every service the Helm chart declares (the keys under
# `services:` in its values.yaml), one a line. Needs only awk: build machines
# may have neither helm nor yq. scripts/ci/check-services.sh compares it with
# what helm reads.
#
#   scripts/services.sh
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
awk '/^[^ #]/ { on = /^services:/ }
  on && /^  [A-Za-z0-9_-]+:/ { sub(/:.*/, ""); sub(/^ +/, ""); print; n++ }
  END { if (!n) { print "no services in " FILENAME > "/dev/stderr"; exit 1 } }' \
  "$root"/deploy/helm/*/values.yaml
