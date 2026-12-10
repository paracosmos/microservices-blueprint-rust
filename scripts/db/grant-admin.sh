#!/usr/bin/env sh
# Grants (or with --revoke, removes) the admin role for a member who has already signed up.
# There is no default admin account and no API for this, by design.
#
#   scripts/db/grant-admin.sh alice@example.com                       # uses $APP__DATABASE__URL
#   APP__DATABASE__URL="mysql://u:p@host:3306/user" scripts/db/grant-admin.sh alice@example.com
#   scripts/db/grant-admin.sh alice@example.com .data/user.sqlite      # local SQLite fallback
#   scripts/db/grant-admin.sh --revoke alice@example.com
#
# The member signs in again (or refreshes) to get a token with "role":"admin".
# Uses psql or mysql when installed, otherwise their Docker image (Linux host network); SQLite needs
# sqlite3 or python3. Percent-encoded characters in the URL are not decoded.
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
# Matched rows, not changed rows, so granting twice still reports the member.
matched="SELECT COUNT(*) FROM users WHERE email = '$email' AND deleted_at IS NULL"

# Splits scheme://[user[:password]@]host[:port]/db[?query] into variables.
# The password goes to the client through its environment, never on a command line.
split_url() {
  rest=${1#*://}
  authority=${rest%%/*}
  db=${rest#*/}
  db=${db%%\?*}
  creds=
  case "$authority" in *@*) creds=${authority%@*}; authority=${authority##*@} ;; esac
  user=${creds%%:*}
  pass=
  case "$creds" in *:*) pass=${creds#*:} ;; esac
  host=${authority%%:*}
  port=$2
  [ "$authority" = "$host" ] || port=${authority#*:}
}

case "$url" in
  postgres://* | postgresql://*)
    split_url "$url" 5432
    export PGHOST="$host" PGPORT="$port" PGUSER="$user" PGPASSWORD="$pass" PGDATABASE="$db"
    sql="$update; $matched;"
    if command -v psql >/dev/null 2>&1; then
      changed=$(printf '%s\n' "$sql" | psql -v ON_ERROR_STOP=1 -qAt)
    else
      changed=$(printf '%s\n' "$sql" | docker run --rm -i --network host \
        -e PGHOST -e PGPORT -e PGUSER -e PGPASSWORD -e PGDATABASE postgres:17-alpine \
        psql -v ON_ERROR_STOP=1 -qAt)
    fi
    ;;
  mysql://*)
    split_url "$url" 3306
    export MYSQL_PWD="$pass"
    sql="$update; $matched;"
    if command -v mysql >/dev/null 2>&1; then
      changed=$(mysql -h "$host" -P "$port" -u "$user" -N -B "$db" -e "$sql")
    else
      changed=$(docker run --rm -e MYSQL_PWD --network host mysql:8.4 \
        mysql -h "$host" -P "$port" -u "$user" -N -B "$db" -e "$sql")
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
  if [ "$role" = "NULL" ]; then echo "removed admin from $email"; else echo "granted admin to $email"; fi
else
  echo "no member with email $email (sign up first)" >&2
  exit 1
fi
