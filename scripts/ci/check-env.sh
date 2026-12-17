#!/usr/bin/env sh
# Checks that the deploy targets agree with the shared list of settings
# (.env.prod.sample) and prints each mismatch.
#
#   scripts/ci/check-env.sh
set -eu

cd "$(dirname "$0")/../.."
. scripts/lib/env-list.sh
shared=.env.prod.sample
runtime=kotlin
[ ! -f Cargo.toml ] || runtime=rust
bad=0
fail() { echo "FAIL $*"; bad=$((bad + 1)); }
has() { env_keys "$1" | grep -q "^$2 "; }
tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT

# Every key says who gets it and appears once; a sample holds no real secret.
targets="$(sh scripts/services.sh | tr '\n' ' ')edge deploy"
for file in "$shared" deploy/*/env.sample; do
  for key in $(env_keys "$file" | awk '$2 == "-" { print $1 }'); do fail "$file: $key has no @for"; done
  for key in $(env_keys "$file" | cut -d' ' -f1 | sort | uniq -d); do fail "$file: $key appears twice"; done
  for key in $(env_keys "$file" | awk '/ @sensitive/ { print $1 }'); do
    ! grep -E "^(# )?$key=" "$file" | grep -vE "=(\"\"|'')?\$|<[a-z-]+>" > /dev/null || fail "$file: $key has a value"
  done
  # A misspelled name would drop the key from its service without an error.
  env_keys "$file" > "$tmp"
  while read -r key to marks; do
    for name in $(echo "$to" | tr ',' ' '); do
      case " $targets - " in *" $name "*) ;; *) fail "$file: $key is for $name, which is none of: $targets" ;; esac
    done
    for mark in $marks; do
      case $mark in
        @required | @sensitive | @override | @only=rust | @only=kotlin) ;;
        *) fail "$file: $key has an unknown mark $mark" ;;
      esac
    done
  done < "$tmp"
done

# A target adds keys, and changes a shared one only on purpose.
for file in deploy/*/env.sample; do
  env_keys "$file" > "$tmp"
  while read -r key _ marks; do
    case " $marks " in
      *" @override "*) has "$shared" "$key" || fail "$file: $key overrides nothing" ;;
      *) ! has "$shared" "$key" || fail "$file: $key is a shared key (no @override)" ;;
    esac
  done < "$tmp"
  # The file made from the two samples loads the way the deploy scripts load it.
  cat "$shared" "$file" > "$tmp"
  env -i sh -eu "$tmp" || fail "$shared with $file is not valid shell"
done

# The fly deploy reads the keys of its sample and no others.
used=$(grep -ohE 'FLY_[A-Z_]+' scripts/fly/*.sh .github/workflows/fly.yml .github/workflows/purge-withdrawn.yml | sort -u)
for key in $used; do has deploy/fly/env.sample "$key" || fail "deploy/fly/env.sample: no $key, which the deploy reads"; done
env_keys deploy/fly/env.sample > "$tmp"
while read -r key _ marks; do
  case " $marks " in
    *" @only=$runtime "*) ;;
    *" @only="*) continue ;;
  esac
  printf '%s\n' "$used" | grep -qx "$key" || fail "deploy/fly/env.sample: nothing reads $key"
done < "$tmp"

# The same for the Oracle Cloud deploy, whose keys are GitHub secrets.
oracle=deploy/oracle-k3s/env.sample
if [ -f "$oracle" ]; then
  used=$(grep -ohE 'secrets\.[A-Z_]+' .github/workflows/micro*.yml | cut -d. -f2 | grep -vxE 'GITHUB_TOKEN|ENV_PROD|SMOKE_EMAIL' | sort -u)
  for key in $used; do has "$oracle" "$key" || fail "$oracle: no $key, which the deploy reads"; done
  for key in $(env_keys "$oracle" | cut -d' ' -f1); do
    printf '%s\n' "$used" | grep -qx "$key" || fail "$oracle: nothing reads $key"
  done
fi

# What a service gets unchanged has the same name in a local run.
for service in user board; do
  for key in $(env_keys_for "$service"); do
    grep -qE "^# $key=" "$shared" || has .env.sample "$key" || fail ".env.sample: no $key, which $service gets"
  done
done

# The deploy scripts read every shared key that no service gets unchanged.
for key in $(env_keys "$shared" | awk '$2 ~ /edge|deploy/ { print $1 }'); do
  grep -qrw -- "$key" scripts/fly scripts/k8s scripts/lib || fail "$shared: no deploy script reads $key"
done

# A setting of a local run is also in the shared list, unless the deploy
# scripts make it (the profile, database, broker and telemetry settings).
for key in $(env_keys .env.sample | cut -d' ' -f1); do
  case $key in
    APP_PROFILE | APP__DATABASE__* | APP__EVENTS__* | APP__TELEMETRY__* | APP__ADMIN__LOCAL_SEED) ;;
    *) has "$shared" "$key" || fail "$shared: no $key, which .env.sample has" ;;
  esac
done

# The names used before .env.prod; only the runbook's rename note and the
# purge workflow, which warns about the old secret, have them.
! git grep -nE 'ENV_FLY|\.env\.fly|\.env\.k8s\.sample' -- . ':!scripts/ci/check-env.sh' ':!docs/runbook.md' \
  ':!.github/workflows/purge-withdrawn.yml' ||
  fail "an old name is back"

[ "$bad" -eq 0 ] || { echo "$bad mismatches"; exit 1; }
echo "all passed"
