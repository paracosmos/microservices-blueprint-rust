# shellcheck shell=sh
# Reads the list of deploy settings: .env.prod.sample, whose header explains
# the `@` lines, and deploy/<target>/env.sample. Sourced from the repository
# root.

# One line a key of the given samples: KEY, its @for list (- if none), and the
# other marks.
env_keys() {
  awk '
    /^# @/ { mark = substr($0, 3); next }
    /^$/ { mark = "" }
    /^(# )?[A-Z][A-Z0-9_]*=/ {
      key = $0; sub(/^# /, "", key); sub(/=.*/, "", key)
      to = "-"; rest = ""
      n = split(mark, word, " ")
      for (i = 1; i <= n; i++)
        if (word[i] ~ /^@for=/) to = substr(word[i], 6)
        else rest = rest " " word[i]
      print key " " to rest
    }' "$@"
}

# The shared keys that service $1 gets unchanged.
env_keys_for() {
  env_keys .env.prod.sample | awk -v s="$1" '{ n = split($2, to, ","); for (i = 1; i <= n; i++) if (to[i] == s) print $1 }'
}

# KEY=VALUE lines of the keys of service $1, from the environment.
pass_env() {
  for key in $(env_keys_for "$1"); do
    eval "printf '%s=%s\n' \"$key\" \"\${$key:-}\""
  done
}

# KEY=VALUE lines of user's file storage, which has names of its own in the
# shared list because board reads the same settings.
user_storage_env() {
  cat <<EOF
APP__STORAGE__ENABLED=${USER_STORAGE__ENABLED:-}
APP__STORAGE__PROVIDER=${USER_STORAGE__PROVIDER:-}
APP__STORAGE__BUCKET=${USER_STORAGE__BUCKET:-}
APP__STORAGE__PUBLIC_BASE_URL=${USER_STORAGE__PUBLIC_BASE_URL:-}
APP__STORAGE__SUPABASE__URL=${USER_STORAGE__SUPABASE__URL:-}
APP__STORAGE__SUPABASE__SECRET_KEY=${USER_STORAGE__SUPABASE__SECRET_KEY:-}
APP__STORAGE__S3__REGION=${USER_STORAGE__S3__REGION:-}
APP__STORAGE__S3__ENDPOINT=${USER_STORAGE__S3__ENDPOINT:-}
APP__STORAGE__S3__ACCESS_KEY_ID=${USER_STORAGE__S3__ACCESS_KEY_ID:-}
APP__STORAGE__S3__SECRET_ACCESS_KEY=${USER_STORAGE__S3__SECRET_ACCESS_KEY:-}
EOF
}

# Checks the filled-in file $1 of target $2: fails when a required key is
# empty, and names the keys that no target reads.
check_env_file() {
  keys=$(env_keys .env.prod.sample "deploy/$2/env.sample")
  missing=
  for key in $(printf '%s\n' "$keys" | awk '/ @required/ { print $1 }'); do
    grep -E "^$key=" "$1" | tail -1 | grep -qE "^$key=[\"']?[^\"']" || missing="$missing $key"
  done
  [ -z "$missing" ] || { echo "$1: no value for$missing" >&2; return 1; }
  sed -nE 's/^([A-Za-z_][A-Za-z0-9_]*)=.*/\1/p' "$1" | sort -u | while read -r key; do
    printf '%s\n' "$keys" | grep -q "^$key " || echo "$1: $key is not in the samples and is ignored" >&2
  done
}
