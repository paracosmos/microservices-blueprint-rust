#!/usr/bin/env sh
# Writes openapi/<service>.json, the OpenAPI document each service's code
# builds, without running the services. Commit the files: CI fails when they
# differ from the code, and checks them for breaking changes against main.
#
#   scripts/openapi-export.sh
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
mkdir -p openapi
UPDATE_OPENAPI=1 cargo test --workspace --locked -q the_committed_openapi_document_is_current > /dev/null
ls openapi/*.json
