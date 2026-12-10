#!/usr/bin/env sh
# Grants (or with --revoke, removes) the admin role for a member who has already signed up.
# There is no default admin account and no API for this, by design.
#
#   scripts/db/grant-admin.sh alice@example.com                       # uses $APP__DATABASE__URL
#   scripts/db/grant-admin.sh alice@example.com "postgres://u:p@host:5432/user"
#   scripts/db/grant-admin.sh alice@example.com "mysql://u:p@host:3306/user"
#   scripts/db/grant-admin.sh alice@example.com .data/user.sqlite      # local SQLite fallback
#   scripts/db/grant-admin.sh --revoke alice@example.com
#
# The member signs in again (or refreshes) to get a token with "role":"admin".
# Uses psql or mysql when installed, otherwise their official Docker image; SQLite needs sqlite3 or python3.
set -eu

role="'admin'"
if [ "${1:-}" = "--revoke" ]; then
  role="NULL"
  shift
fi
[ $# -ge 1 ] || { sed -n '2,12p' "$0" >&2; exit 2; }

# Emails are stored trimmed and lower-cased; anything that could break out of the SQL string is refused.
email=$(printf '%s' "$1" | tr -d '[:space:]' | tr '[:upper:]' '[:lower:]')
case "$email" in
  *\'* | *\"* | *\\* | *\;* | *@*@* | "" ) echo "not an email address: $1" >&2; exit 2 ;;
  ?*@?*) ;;
  *) echo "not an email address: $1" >&2; exit 2 ;;
esac
url="${2:-${APP__DATABASE__URL:-}}"
[ -n "$url" ] || { echo "give the user database URL or set APP__DATABASE__URL" >&2; exit 2; }

update="UPDATE users SET role = $role WHERE email = '$email'"

case "$url" in
  postgres://* | postgresql://*)
    sql="$update RETURNING 1;"
    if command -v psql >/dev/null 2>&1; then
      out=$(printf '%s\n' "$sql" | psql "$url" -v ON_ERROR_STOP=1 -qAt)
    else
      out=$(printf '%s\n' "$sql" | docker run --rm -i --network host postgres:17-alpine \
        psql "$url" -v ON_ERROR_STOP=1 -qAt)
    fi
    changed=$(printf '%s' "$out" | grep -c '^1$' || true)
    ;;
  mysql://*)
    rest=${url#mysql://}
    creds=${rest%%@*}
    hostpart=${rest#*@}
    hostport=${hostpart%%/*}
    db=${hostpart#*/}
    db=${db%%\?*}
    host=${hostport%%:*}
    port=3306
    [ "$hostport" = "$host" ] || port=${hostport#*:}
    sql="$update; SELECT ROW_COUNT();"
    if command -v mysql >/dev/null 2>&1; then
      changed=$(MYSQL_PWD=${creds#*:} mysql -h "$host" -P "$port" -u "${creds%%:*}" -N -B "$db" -e "$sql")
    else
      changed=$(docker run --rm -e MYSQL_PWD="${creds#*:}" --network host mysql:8.4 \
        mysql -h "$host" -P "$port" -u "${creds%%:*}" -N -B "$db" -e "$sql")
    fi
    ;;
  *.sqlite | *.db | sqlite://*)
    file=${url#sqlite://}
    [ -f "$file" ] || { echo "no SQLite file at $file" >&2; exit 1; }
    if command -v sqlite3 >/dev/null 2>&1; then
      changed=$(sqlite3 "$file" "$update; SELECT changes();")
    elif command -v python3 >/dev/null 2>&1; then
      changed=$(python3 -c 'import sqlite3, sys
c = sqlite3.connect(sys.argv[1]); n = c.execute(sys.argv[2]).rowcount; c.commit(); print(n)' "$file" "$update")
    else
      echo "install sqlite3 (or python3) to change a SQLite file" >&2; exit 2
    fi
    ;;
  *) echo "unsupported database URL (postgres://, mysql:// or a .sqlite file)" >&2; exit 2 ;;
esac

if [ "$changed" = "1" ]; then
  if [ "$role" = "NULL" ]; then echo "removed admin from $email"; else echo "granted admin to $email"; fi
else
  echo "no member with email $email (sign up first)" >&2
  exit 1
fi
