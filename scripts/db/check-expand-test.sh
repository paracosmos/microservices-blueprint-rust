#!/usr/bin/env bash
# Tests of check-expand.sh in a throwaway repository.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT
mkdir -p "$t/scripts/db" "$t/migrations/user/postgresql"
cp "$here/check-expand.sh" "$t/scripts/db/"
cd "$t"
git init -q
git -c user.name=t -c user.email=t@example.com commit -q --allow-empty -m base
file=migrations/user/postgresql/V2__x.sql
fails=0
expect() { # exit code, SQL
  local c=0
  printf '%b\n' "$2" >"$file"
  git add -N "$file"
  scripts/db/check-expand.sh HEAD >out 2>&1 || c=$?
  if [ "$c" = "$1" ]; then echo "ok   $2"; else echo "FAIL expected $1, got $c: $2"; fails=$((fails + 1)); fi
}
expect 0 'CREATE TABLE t (id int NOT NULL, a text);'
expect 0 'ALTER TABLE t ADD COLUMN a text;'
expect 0 'ALTER TABLE t ADD COLUMN a int NOT NULL DEFAULT 0, ADD COLUMN b text;'
expect 0 'ALTER TABLE t ADD COLUMN a numeric(10,2) CHECK (a IS NOT NULL OR b > 0);'
expect 0 'ALTER TABLE t ALTER COLUMN a DROP NOT NULL;'
expect 0 "ALTER TABLE t ADD COLUMN a text NOT NULL DEFAULT 'drop it; now';"
expect 0 '-- DROP TABLE t\nCREATE INDEX i ON t (a);'
expect 0 '-- contract: nothing reads x since 1.4\nALTER TABLE t DROP COLUMN x;'
expect 1 'ALTER TABLE t DROP COLUMN x;'
expect 1 'ALTER TABLE t\n\tDROP COLUMN x;'
expect 1 'drop table t;'
expect 1 'ALTER TABLE t RENAME TO u;'
expect 1 'ALTER TABLE t ALTER COLUMN x\tTYPE text;'
expect 1 'ALTER TABLE t ALTER COLUMN "a b" SET DATA TYPE text;'
expect 1 'ALTER TABLE t ALTER x SET NOT NULL;'
expect 1 'ALTER TABLE t ALTER COLUMN x DROP DEFAULT;'
expect 1 'ALTER TABLE t ADD COLUMN a text NOT NULL;'
expect 1 'ALTER TABLE t ADD COLUMN a text NOT NULL, ADD COLUMN b int DEFAULT 0;'
expect 1 'ALTER TABLE t ADD COLUMN a int\n  ,ADD COLUMN b text NOT NULL;'
expect 1 'ALTER TABLE t ADD COLUMN generated_at timestamptz NOT NULL;'
expect 1 'ALTER TABLE t ADD COLUMN is_default boolean NOT NULL;'
expect 0 'ALTER TABLE t ADD COLUMN n int GENERATED ALWAYS AS IDENTITY NOT NULL;'
c=0
scripts/db/check-expand.sh nonsense >out 2>&1 || c=$?
[ "$c" != 0 ] || { echo "FAIL an unknown base must fail"; fails=$((fails + 1)); }
[ "$fails" = 0 ] || exit 1
echo "all passed"
