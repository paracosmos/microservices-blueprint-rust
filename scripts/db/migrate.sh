#!/usr/bin/env sh
# Applies migrations/<service>/postgresql with Flyway.
#
#   scripts/db/migrate.sh user  "postgres://u:p@host:5432/db?sslmode=require"
#   scripts/db/migrate.sh board "$BOARD_DATABASE_URL"
#
# Uses a local `flyway` CLI if installed, otherwise the flyway/flyway Docker image.
# Migrations run without the services' statement cap, which a session pooler may hand on.
set -eu

svc="$1"
url="$2"
root=$(cd "$(dirname "$0")/../.." && pwd)
dir="$root/migrations/$svc/postgresql"
[ -d "$dir" ] || { echo "no migrations for '$svc' at $dir" >&2; exit 1; }

# postgres://user:password@host:port/db?query -> JDBC URL, user, password.
rest=${url#*://}
creds=${rest%%@*}
hostpart=${rest#*@}
db_user=${creds%%:*}
db_password=${creds#*:}
jdbc="jdbc:postgresql://$hostpart"

if command -v flyway >/dev/null 2>&1; then
  flyway -url="$jdbc" -user="$db_user" -password="$db_password" \
    -locations="filesystem:$dir" -initSql="SET statement_timeout = 0" migrate
else
  docker run --rm -v "$dir:/flyway/sql:ro" flyway/flyway:13 \
    -url="$jdbc" -user="$db_user" -password="$db_password" \
    -initSql="SET statement_timeout = 0" migrate
fi
