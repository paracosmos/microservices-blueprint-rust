#!/usr/bin/env sh
# Generates an RS256 key pair for local development and prints the
# environment variables the services read. Keys are written to ./.keys
# (gitignored) and must never be committed.
#
#   ./scripts/gen-jwt-keys.sh            # writes .keys/ and prints exports
#   eval "$(./scripts/gen-jwt-keys.sh)"  # exports into the current shell
set -eu

dir="${1:-.keys}"
mkdir -p "$dir"
if [ ! -f "$dir/jwt-private.pem" ]; then
  openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$dir/jwt-private.pem" 2>/dev/null
  openssl pkey -in "$dir/jwt-private.pem" -pubout -out "$dir/jwt-public.pem"
fi

# Single-line values with literal \n, the form fly secrets and .env files accept.
oneline() { awk 'BEGIN{ORS="\\n"} {print}' "$1"; }

printf "export APP__AUTH__JWT__PRIVATE_KEY_PEM='%s'\n" "$(oneline "$dir/jwt-private.pem")"
printf "export APP__GATEWAY__JWT__PUBLIC_KEY_PEM='%s'\n" "$(oneline "$dir/jwt-public.pem")"
