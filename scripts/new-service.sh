#!/usr/bin/env sh
# Adds a service from templates/service: the crates, config profiles,
# migrations and fly app, registered in the workspace, the Helm chart (on,
# but off on the Oracle Micro nodes), the static Envoy, compose and the fly
# build matrix. Then write the domain (docs/add-service.md).
#
#   scripts/new-service.sh <name> <port>
#
# <name>: 2 to 20 lowercase letters and digits, starting with a letter.
# Exit status: 0 added, 2 refused (nothing changed), 1 failed (nothing changed).
# shellcheck disable=SC2016 # awk programs are single-quoted
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

usage() { echo "usage: scripts/new-service.sh <name> <port>" >&2; exit 2; }
refuse() { echo "refused: $*" >&2; exit 2; }
fail() { echo "failed: $*" >&2; exit 1; }

[ $# -eq 2 ] || usage
name=$1
port=$2

# Names: the crate, module, Helm key, database and compose service at once.
case $name in
  [a-z]*[!a-z0-9]* | [!a-z]* | ? | ?????????????????????*)
    refuse "the name must be 2 to 20 lowercase letters and digits, starting with a letter" ;;
esac
reserved="core db query messaging edge templates tmplsvc postgres mysql redis rabbitmq opensearch envoy"
reserved="$reserved pgdata osdata api auth users terms posts files admin members comments audit health internal"
reserved="$reserved public none template0 template1"
case " $reserved " in
  *" $name "*) refuse "$name is reserved" ;;
esac
case $port in
  [1-9][0-9][0-9][0-9] | [1-9][0-9][0-9][0-9][0-9]) ;;
  *) refuse "the port must be a number from 1024 to 65535" ;;
esac
[ "$port" -ge 1024 ] && [ "$port" -le 65535 ] || refuse "the port must be a number from 1024 to 65535"

values=deploy/helm/blueprint/values.yaml
micro_values=deploy/oracle-k3s/values.yaml
envoy=deploy/envoy/envoy.yaml.tmpl
render=scripts/envoy/render.sh
compose=deploy/compose/dev.yml
initdb=deploy/compose/initdb/01-databases.sql
fly_matrix=.github/workflows/fly.yml
template=templates/service

scripts/services.sh | grep -qx "$name" && refuse "$name is a service already"
for path in "services/$name" "migrations/$name" "deploy/fly/$name.toml"; do
  [ ! -e "$path" ] || refuse "$path exists"
done

# Ports in use: the services', the edge defaults and the compose ones.
used=$( {
  awk '/^[^ #]/ { on = /^services:/ } on && /^    port: [0-9]+/ { print $2 }' "$values"
  sed -n 's/.*_PORT:-\([0-9]*\)}.*/\1/p' "$render"
  echo 8080 5432 3306 6379 5672 15672 9200 9901 | tr ' ' '\n'
} )
printf '%s\n' "$used" | grep -qx "$port" && refuse "port $port is in use"

# Paths: neither prefix may equal or nest with a declared route path, or the
# static edge (first match wins) would send requests to the wrong service.
public_path=/api/v1/$name
admin_path=/api/v1/admin/$name
# shellcheck disable=SC2013 # route paths have no spaces
for declared in $(sed -n 's/.*{ *path: *\([^ ,}]*\).*/\1/p' "$values"); do
  for mine in "$public_path" "$admin_path"; do
    case "$declared/" in "$mine/"*) refuse "$mine overlaps the route $declared" ;; esac
    case "$mine/" in "$declared/"*) refuse "$mine overlaps the route $declared" ;; esac
  done
done

command -v rustfmt > /dev/null || fail "rustfmt is needed (rustup component add rustfmt)"

# Where each file gets its lines: every marker once, and the shapes the
# structural inserts rely on.
for marker in "$envoy:# new-service: public-rules" "$envoy:# new-service: routes" \
  "$envoy:# new-service: clusters" "$render:# new-service: defaults-doc" \
  "$render:# new-service: defaults" "$compose:# new-service: envoy-env" \
  "$compose:# new-service: services" "$initdb:-- new-service: databases"; do
  file=${marker%%:*}
  text=${marker#*:}
  [ "$(grep -c -- "$text\$" "$file")" -eq 1 ] || fail "$file needs the line '$text' once"
done
for file in "$values" "$micro_values"; do
  [ "$(grep -c '^services:' "$file")" -eq 1 ] || fail "$file needs one top-level services: key"
  grep -Eq '^  [a-z][a-z0-9-]*:' "$file" || fail "$file lists no service two spaces in"
done
grep -q '^members = \[$' Cargo.toml || fail "Cargo.toml needs 'members = [' on a line of its own"
grep -Eq '^[a-z0-9-]+ = \{ path = "services/' Cargo.toml || fail "Cargo.toml has no service dependency"
[ "$(grep -Ec '^ +service: \[.*\]' "$fly_matrix")" -eq 1 ] || fail "$fly_matrix needs one 'service: [...]' line"

# Everything is made in a scratch directory first; files move into place
# only when all of it worked, and a failure while moving puts them back.
work=$(mktemp -d)
moved=""
created=""
done_ok=""
cleanup() {
  if [ -z "$done_ok" ]; then
    for file in $moved; do cp "$work/backup/$file" "$file"; done
    for path in $created; do rm -rf "$path"; done
  fi
  rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 1' INT TERM HUP

upper=$(printf %s "$name" | tr '[:lower:]' '[:upper:]')
pascal=$(printf %s "$name" | cut -c1 | tr '[:lower:]' '[:upper:]')$(printf %s "$name" | cut -c2-)
render_text() { sed -e "s/tmplsvc/$name/g; s/Tmplsvc/$pascal/g; s/TMPLSVC/$upper/g; s/18999/$port/g"; }

# The service tree, with names in paths and file contents replaced.
mkdir -p "$work/new/services/$name" "$work/new/migrations/$name" "$work/new/deploy/fly"
(cd "$template" && find . -type f ! -path './migrations/*' ! -name fly.toml) |
  while read -r file; do
    out="$work/new/services/$name/$(printf %s "${file#./}" | render_text)"
    mkdir -p "$(dirname "$out")"
    render_text < "$template/$file" > "$out"
  done
(cd "$template/migrations" && find . -type f) | while read -r file; do
  out="$work/new/migrations/$name/${file#./}"
  mkdir -p "$(dirname "$out")"
  render_text < "$template/migrations/$file" > "$out"
done
render_text < "$template/fly.toml" > "$work/new/deploy/fly/$name.toml"
# Longer names can push lines past the width rustfmt keeps.
find "$work/new/services" -name '*.rs' -exec rustfmt --edition 2024 {} + ||
  fail "rustfmt refused the rendered sources"

# The registrations, each written to a copy.
mkdir -p "$work/backup" "$work/edit"
for file in Cargo.toml "$values" "$micro_values" "$envoy" "$render" "$compose" "$initdb" "$fly_matrix"; do
  mkdir -p "$work/backup/$(dirname "$file")" "$work/edit/$(dirname "$file")"
  cp "$file" "$work/backup/$file"
  cp "$file" "$work/edit/$file"
done

# Runs awk on the copy of a file in place: edit <file> <awk arguments...>
edit() {
  target=$1
  shift
  awk "$@" "$work/edit/$target" > "$work/next" || fail "editing $target"
  mv "$work/next" "$work/edit/$target"
}

# Blocks go to awk through the environment: awk -v rejects newlines and expands backslashes.
before() { # file marker block: the block goes on the lines before the marker
  NEW_SERVICE_BLOCK=$3
  export NEW_SERVICE_BLOCK
  edit "$1" -v marker="$2" '
    index($0, marker) && substr($0, length($0) - length(marker) + 1) == marker { print ENVIRON["NEW_SERVICE_BLOCK"] }
    { print }'
}

# Cargo.toml: members before the list's closing bracket, dependencies after
# the last service crate.
edit Cargo.toml -v name="$name" '
  /^members = \[$/ { inside = 1 }
  inside && /^\]$/ {
    n = split("contracts domain application adapters app", part, " ")
    for (i = 1; i <= n; i++) printf "    \"services/%s/%s\",\n", name, part[i]
    inside = 0
  }
  { print }'
last=$(grep -En '^[a-z0-9-]+ = \{ path = "services/' "$work/edit/Cargo.toml" | tail -1 | cut -d: -f1)
edit Cargo.toml -v name="$name" -v last="$last" '
  { print }
  NR == last {
    n = split("contracts domain application adapters", part, " ")
    for (i = 1; i <= n; i++) printf "%s-%s = { path = \"services/%s/%s\" }\n", name, part[i], name, part[i]
  }'

services_end() { # file block: the block goes after the last entry line of services:
  NEW_SERVICE_BLOCK=$2
  export NEW_SERVICE_BLOCK
  edit "$1" '
    { line[NR] = $0 }
    END {
      for (i = 1; i <= NR; i++) if (line[i] ~ /^services:/) start = i
      end = NR
      for (i = start + 1; i <= NR; i++) if (line[i] ~ /^[^ #]/) { end = i - 1; break }
      while (end > start && (line[end] ~ /^[ ]*$/ || line[end] ~ /^[ ]*#/)) end--
      for (i = 1; i <= NR; i++) { print line[i]; if (i == end) print ENVIRON["NEW_SERVICE_BLOCK"] }
    }'
}

services_end "$values" "
  $name:
    enabled: true
    image: mbr-$name
    replicas: 2
    port: $port
    public: true
    routes:
      # POST needs a token: the service answers 401 without one.
      items: { path: $public_path, public: true }
      admin: { path: $admin_path }
    existingSecret: $name-secrets
    migrations: true
    resources:
      requests: { cpu: 50m, memory: 64Mi }
      limits: { memory: 256Mi }"
services_end "$micro_values" "  # Not deployed here until it has a database, a Secret and memory on the nodes.
  $name: { enabled: false }"

pad='                        '
before "$envoy" "# new-service: public-rules" "$pad- match: { path_separated_prefix: $public_path }
$pad  requires: *public"
before "$envoy" "# new-service: routes" "$pad- match: { path_separated_prefix: $public_path }
$pad  route: { cluster: $name, timeout: 30s }
$pad- match: { path_separated_prefix: $admin_path }
$pad  route: { cluster: $name, timeout: 30s }"
before "$envoy" "# new-service: clusters" "    - name: $name
      type: LOGICAL_DNS
      dns_lookup_family: AUTO
      connect_timeout: 5s
      per_connection_buffer_limit_bytes: 32768
      load_assignment:
        cluster_name: $name
        endpoints:
          - lb_endpoints:
              - endpoint:
                  address:
                    socket_address: { address: \"@${upper}_HOST@\", port_value: @${upper}_PORT@ }"

before "$render" "# new-service: defaults-doc" "$(printf '#   ENVOY_%s_HOST, ENVOY_%s_PORT   %s HTTP (host.docker.internal:%s)' "$upper" "$upper" "$name" "$port")"
before "$render" "# new-service: defaults" "s|@${upper}_HOST@|\${ENVOY_${upper}_HOST:-host.docker.internal}|g
s|@${upper}_PORT@|\${ENVOY_${upper}_PORT:-$port}|g"

before "$compose" "# new-service: envoy-env" "      ENVOY_${upper}_HOST: \${ENVOY_${upper}_HOST:-host.docker.internal}"
before "$compose" "# new-service: services" "  migrate-$name:
    profiles: [migrate, app]
    image: flyway/flyway:13
    command: -url=jdbc:postgresql://postgres:5432/$name -user=$name -password=$name migrate
    volumes:
      - ../../migrations/$name/postgresql:/flyway/sql:ro
    depends_on:
      postgres: { condition: service_healthy }

  $name:
    <<: *app
    image: \${${upper}_IMAGE:-localhost:5000/mbr-$name:local}
    mem_limit: \${APP_MEMORY:-256m}
    environment:
      APP_PROFILE: local
      APP__DATABASE__URL: postgres://$name:$name@postgres:5432/$name
      APP__EVENTS__REDIS__URL: redis://redis:6379
      APP__EVENTS__AMQP__URL: amqp://blueprint:blueprint@rabbitmq:5672/%2f
    ports: [\"127.0.0.1:$port:$port\"]
    depends_on:
      migrate-$name: { condition: service_completed_successfully }
      redis: { condition: service_healthy }
      rabbitmq: { condition: service_healthy }
"

before "$initdb" "-- new-service: databases" "CREATE ROLE \"$name\" LOGIN PASSWORD '$name';
CREATE DATABASE \"$name\" OWNER \"$name\";"

sed -E "s/^( +service: \[.*)\]/\1, $name]/" "$work/backup/$fly_matrix" > "$work/edit/$fly_matrix" ||
  fail "editing $fly_matrix"

# Every copy must differ from its original: a silent no-op is a failure.
for file in Cargo.toml "$values" "$micro_values" "$envoy" "$render" "$compose" "$initdb" "$fly_matrix"; do
  ! cmp -s "$work/backup/$file" "$work/edit/$file" || fail "$file did not change"
done

for path in "services/$name" "migrations/$name" "deploy/fly/$name.toml"; do
  created="$created $path"
  cp -R "$work/new/$path" "$path"
done
for file in Cargo.toml "$values" "$micro_values" "$envoy" "$render" "$compose" "$initdb" "$fly_matrix"; do
  moved="$moved $file"
  cp "$work/edit/$file" "$file"
done
done_ok=1

cat << EOF
Added $name on port $port. Next:
  cargo test -p $name-domain -p $name-application -p $name-adapters -p $name-app
  scripts/ci/check-services.sh
  docs/add-service.md: replace the sample Item, then the files this script leaves to you.
EOF
