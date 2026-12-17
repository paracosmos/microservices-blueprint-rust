#!/usr/bin/env sh
# Fails when an openapi/<service>.json breaks a client of the same file at
# <base> (for example FETCH_HEAD of main), with oasdiff. A service without a
# file at <base> is new and skipped. An intended breaking change is listed in
# openapi/breaking-ignore.txt (oasdiff's --err-ignore format).
#
#   scripts/ci/check-openapi-breaking.sh <base>
#
# Needs oasdiff on PATH (scripts/ci/install-oasdiff.sh).
set -eu

[ $# -eq 1 ] || { echo "usage: scripts/ci/check-openapi-breaking.sh <base>" >&2; exit 2; }
base=$1
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

ignore=
[ ! -f openapi/breaking-ignore.txt ] || ignore="--err-ignore openapi/breaking-ignore.txt"
fails=0
for file in openapi/*.json; do
  name=$(basename "$file")
  if ! git show "$base:$file" > "$tmp/$name" 2> /dev/null; then
    echo "skip $file: not at $base"
    continue
  fi
  # shellcheck disable=SC2086 # $ignore is a flag and its value
  if oasdiff breaking "$tmp/$name" "$file" --fail-on ERR $ignore; then
    echo "ok   $file"
  else
    echo "FAIL $file breaks clients of $base"
    fails=$((fails + 1))
  fi
done
[ "$fails" -eq 0 ] && echo "all passed"
