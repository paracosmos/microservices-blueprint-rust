#!/usr/bin/env sh
# Grants (or with --revoke, removes) the admin role for a member who has already signed up.
# There is no default admin account and no API for this, by design.
#
#   scripts/db/grant-admin.sh alice@example.com                       # uses $APP__DATABASE__URL
#   scripts/db/grant-admin.sh alice@example.com .data/user.sqlite      # a local SQLite file
#   scripts/db/grant-admin.sh --revoke alice@example.com
#
# The member signs in again (or refreshes) to get a token with "role":"admin".
# A network database URL is read from APP__DATABASE__URL only, so its password stays off the
# command line. Uses psql or mysql (Oracle client) when installed, otherwise their Docker image (Linux
# host network); SQLite needs sqlite3 or python3. Percent-encoded characters in the URL are not decoded,
# and IPv6 host literals are not supported.
set -eu

revoke=
if [ "${1:-}" = "--revoke" ]; then
  revoke=1
  shift
fi
[ $# -ge 1 ] || { sed -n '2,12p' "$0" >&2; exit 2; }

# Emails are stored lower-cased; anything that could break out of the SQL string is refused.
email=$(printf '%s' "$1" | tr '[:upper:]' '[:lower:]')
case "$email" in
  *[[:space:]]* | *\'* | *\"* | *\\* | *\;* | *@*@* | "" ) echo "not an email address: $1" >&2; exit 2 ;;
  ?*@?*) ;;
  *) echo "not an email address: $1" >&2; exit 2 ;;
esac
url="${2:-${APP__DATABASE__URL:-}}"
[ -n "$url" ] || { echo "set APP__DATABASE__URL to the user database URL" >&2; exit 2; }
if [ -n "${2:-}" ]; then
  case "$2" in
    *://*) echo "pass a database URL through APP__DATABASE__URL, not as an argument" >&2; exit 2 ;;
  esac
fi

# Builds the statements for table $1. Only an active member who is not suspended is granted; revoke clears any row with
# that email. Matched rows, not changed rows, so running twice still reports the member.
statements() {
  if [ -n "$revoke" ]; then
    update="UPDATE $1 SET role = NULL WHERE email = '$email'"
    matched="SELECT COUNT(*) FROM $1 WHERE email = '$email'"
  else
    update="UPDATE $1 SET role = 'admin' WHERE email = '$email' AND deleted_at IS NULL AND suspended_at IS NULL"
    matched="SELECT COUNT(*) FROM $1 WHERE email = '$email' AND deleted_at IS NULL AND suspended_at IS NULL"
  fi
}
statements users

# Splits scheme://[user[:password]@]host[:port]/db[?query] into variables.
# The password goes to the client through its environment, never on a command line.
split_url() {
  rest=${1#*://}
  authority=${rest%%/*}
  db=${rest#*/}
  query=
  case "$db" in *\?*) query=${db#*\?} ;; esac
  db=${db%%\?*}
  creds=
  case "$authority" in *@*) creds=${authority%@*}; authority=${authority##*@} ;; esac
  user=${creds%%:*}
  pass=
  case "$creds" in *:*) pass=${creds#*:} ;; esac
  host=${authority%%:*}
  port=$2
  [ "$authority" = "$host" ] || port=${authority#*:}
  case "$host" in localhost | 127.0.0.1) local_host=1 ;; *) local_host= ;; esac
  [ "$host" != "[" ] || { echo "IPv6 host literals are not supported; use a host name" >&2; exit 2; }
}

# Prints the value of a query parameter, or nothing.
param() {
  printf '%s' "$query" | tr '&' '\n' | sed -n "s/^$1=//p" | head -n 1
}

case "$url" in
  postgres://* | postgresql://*)
    split_url "$url" 5432
    # The schema the services use: currentSchema (JDBC) or options search_path (libpq, sqlx).
    schema=$(param currentSchema)
    [ -n "$schema" ] || schema=$(param 'options\[search_path\]')
    [ -n "$schema" ] || schema=$(param options | sed -n 's/.*search_path\(=\|%3[dD]\)\([A-Za-z0-9_]*\).*/\2/p')
    case "$schema" in *[!a-zA-Z0-9_]*) echo "unsupported schema: $schema" >&2; exit 2 ;; esac
    # TLS is required unless the database is on this machine.
    sslmode=$(param sslmode)
    [ -n "$sslmode" ] || sslmode=$(param ssl-mode)
    if [ -z "$local_host" ]; then
      case "$sslmode" in
        "") sslmode=require ;;
        disable | allow | prefer) echo "sslmode=$sslmode is refused for a remote database" >&2; exit 2 ;;
      esac
    fi
    [ -n "$sslmode" ] || sslmode=prefer
    # Named in the SQL itself: a connection pooler may drop startup options such as search_path.
    [ -z "$schema" ] || statements "\"$schema\".users"
    export PGHOST="$host" PGPORT="$port" PGUSER="$user" PGPASSWORD="$pass" PGDATABASE="$db" \
      PGSSLMODE="$sslmode"
    sql="$update; $matched;"
    if command -v psql >/dev/null 2>&1; then
      changed=$(printf '%s\n' "$sql" | psql -X -v ON_ERROR_STOP=1 -qAt)
    else
      changed=$(printf '%s\n' "$sql" | docker run --rm -i --network host \
        -e PGHOST -e PGPORT -e PGUSER -e PGPASSWORD -e PGDATABASE -e PGSSLMODE \
        postgres:17-alpine psql -X -v ON_ERROR_STOP=1 -qAt)
    fi
    ;;
  mysql://*)
    split_url "$url" 3306
    export MYSQL_PWD="$pass"
    ssl=$(param ssl-mode | tr '[:lower:]' '[:upper:]')
    if [ -z "$local_host" ]; then
      case "$ssl" in
        "") ssl=REQUIRED ;;
        DISABLED | PREFERRED) echo "ssl-mode=$ssl is refused for a remote database" >&2; exit 2 ;;
      esac
    fi
    [ -n "$ssl" ] || ssl=PREFERRED
    sql="$update; $matched;"
    # TCP even for localhost (the client would use the socket); --ssl-mode needs the Oracle client.
    if command -v mysql >/dev/null 2>&1 && ! mysql --version | grep -qi mariadb; then
      changed=$(mysql --protocol=TCP --ssl-mode="$ssl" -h "$host" -P "$port" -u "$user" -N -B "$db" -e "$sql")
    else
      changed=$(docker run --rm -e MYSQL_PWD --network host mysql:8.4 \
        mysql --protocol=TCP --ssl-mode="$ssl" -h "$host" -P "$port" -u "$user" -N -B "$db" -e "$sql")
    fi
    ;;
  *.sqlite | *.db | sqlite:*)
    file=${url#sqlite:}
    file=${file#//}
    file=${file%%\?*}
    [ -f "$file" ] || { echo "no SQLite file at $file" >&2; exit 1; }
    if command -v sqlite3 >/dev/null 2>&1; then
      changed=$(sqlite3 "$file" "$update; $matched;")
    elif command -v python3 >/dev/null 2>&1; then
      changed=$(python3 -c 'import sqlite3, sys
c = sqlite3.connect(sys.argv[1]); c.execute(sys.argv[2]); c.commit(); print(c.execute(sys.argv[3]).fetchone()[0])' \
        "$file" "$update" "$matched")
    else
      echo "install sqlite3 (or python3) to change a SQLite file" >&2; exit 2
    fi
    ;;
  *) echo "unsupported database URL (postgres://, mysql:// or a .sqlite file)" >&2; exit 2 ;;
esac

if [ "$changed" = "1" ]; then
  if [ -n "$revoke" ]; then echo "removed admin from $email"; else echo "granted admin to $email"; fi
elif [ -n "$revoke" ]; then
  echo "no such member: $email has not signed up" >&2
  exit 1
else
  echo "no such member: $email has not signed up, withdrew or is suspended" >&2
  exit 1
fi
