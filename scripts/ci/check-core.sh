#!/usr/bin/env sh
# Checks that the shared crates name no service, and that services meet only
# through their contracts crates (AGENTS.md, "Dependency direction").
#
#   scripts/ci/check-core.sh
set -eu

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
bad=0

names=$(scripts/services.sh)
any=$(printf '%s' "$names" | tr '\n' '|')

found=$(grep -rnE -- \
  "\"($any)[\".]|logs-($any)([^a-z]|\$)|(^|[^a-z-])($any)-(service|contracts|domain|application|adapters|app|auth)([^a-z]|\$)" \
  crates) && code=0 || code=$?
[ "$code" -le 1 ] || exit "$code"
[ -z "$found" ] || { printf 'FAIL crates/ names a service\n%s\n' "$found"; bad=1; }

# Every crate name in a manifest counts, however the dependency is written.
for name in $names; do
  for manifest in services/"$name"/*/Cargo.toml; do
    awk -v name="$name" -v any="$any" -v crate="$(basename "$(dirname "$manifest")")" '
      { line = $0; sub(/#.*/, "", line) }
      line ~ /^(name|description) *=/ { next }
      {
        gsub(/[^a-z0-9-]+/, " ", line)
        n = split(line, word, " ")
        for (i = 1; i <= n; i++) {
          ours = word[i] ~ "^(" any ")-"
          contracts = word[i] ~ /-contracts$/
          if (crate == "contracts") ok = !ours && word[i] !~ /^blueprint-/
          else if (ours && contracts) ok = crate == "adapters" || crate == "app"
          else ok = !ours || index(word[i], name "-") == 1
          if (!ok) { print "FAIL " FILENAME ":" FNR " may not depend on " word[i]; bad = 1 }
        }
      }
      END { exit bad }' "$manifest" || bad=1
  done
done

[ "$bad" -eq 0 ] || exit 1
echo "all passed"
