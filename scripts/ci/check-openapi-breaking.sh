#!/usr/bin/env sh
# Fails when an openapi/<service>.json breaks a client of the same file at
# <base> (for example FETCH_HEAD of main), with oasdiff, and when a file at
# <base> is gone. A service without a file at <base> is new and skipped. An
# intended breaking change is listed in openapi/breaking-ignore.txt.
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
git rev-parse --verify -q "$base^{commit}" > /dev/null || { echo "unknown base $base" >&2; exit 2; }

ignore=
[ ! -f openapi/breaking-ignore.txt ] || ignore="--err-ignore openapi/breaking-ignore.txt"
fails=0
for file in openapi/*.json; do
  name=$(basename "$file")
  if ! git cat-file -e "$base:$file" 2> /dev/null; then
    echo "skip $file: not at $base"
    continue
  fi
  git show "$base:$file" > "$tmp/$name"
  # shellcheck disable=SC2086 # $ignore is a flag and its value
  if oasdiff breaking "$tmp/$name" "$file" --fail-on ERR $ignore; then
    echo "ok   $file"
  else
    echo "FAIL $file breaks clients of $base; to accept, list these lines in openapi/breaking-ignore.txt:"
    # shellcheck disable=SC2086
    oasdiff breaking "$tmp/$name" "$file" --format singleline $ignore \
      | sed -n 's/^error at [^,]*, in API \(.*\) \[[^]]*\]\. *$/\1/p'
    fails=$((fails + 1))
  fi
done
for file in $(git ls-tree --name-only "$base" openapi/ | grep '\.json$' || true); do
  [ -f "$file" ] && continue
  echo "FAIL $file is at $base and gone here: every client of it breaks"
  fails=$((fails + 1))
done
[ "$fails" -eq 0 ] && echo "all passed"
