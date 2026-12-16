#!/usr/bin/env bash
# Fails when a PostgreSQL migration that is new since a commit could break the
# release that still runs on the other node during a rolling deploy, or after
# a rollback: the schema only grows, and shrinks in a later release.
#
#   scripts/db/check-expand.sh <base commit>
#
# A deliberate exception says so in the file: `-- contract: <reason>`.
set -euo pipefail
cd "$(dirname "$0")/../.."
bad=0
files=$(git diff --name-only --diff-filter=AM "$1" -- 'migrations/*/postgresql/*.sql')
for file in $files; do
  if grep -qE '^-- contract: .+' "$file"; then
    echo "$file: contract"
    continue
  fi
  # One statement a line, without comments, texts and quoted names.
  found=$(sed 's/--.*//' "$file" | tr -s '[:space:]' ' ' | sed -e "s/'[^']*'/text/g" -e 's/"[^"]*"/name/g' | tr ';' '\n' | awk '
    { s = toupper($0); gsub(/DROP NOT NULL/, "", s); bad = 0 }
    s ~ /(^|[ ,(])(DROP|RENAME) / || s ~ /ALTER (COLUMN )?[^ ]+ (SET DATA )?TYPE / || s ~ /SET NOT NULL/ { bad = 1 }
    s ~ /ALTER TABLE/ {
      while (gsub(/\([^()]*\)/, "", s)) {}
      n = split(s, part, ",")
      for (i = 1; i <= n; i++) if (part[i] ~ /(^| )ADD / && part[i] ~ /NOT NULL/ && part[i] !~ / (DEFAULT|GENERATED) /) bad = 1
    }
    bad')
  [ -z "$found" ] || { echo "$file: not only an addition:$found"; bad=1; }
done
exit $bad
