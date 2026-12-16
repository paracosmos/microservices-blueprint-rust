#!/usr/bin/env sh
# Builds one image per service from deploy/docker/Dockerfile and pushes them.
# Used by scripts/k8s/deploy.sh and deploy/jenkins/Jenkinsfile.
#
#   REGISTRY=localhost:5000 scripts/ci/build-images.sh <tag> [service...]
#   PUSH=0 builds without pushing (scripts/e2e/images.sh, the fly workflow).
#   service: a name from scripts/services.sh (default: all of them); its package
#   is <name>-app and its binary <name>. The edge proxy is Envoy: Kubernetes
#   uses Envoy Gateway's image, fly.io builds deploy/envoy.
set -eu

tag=${1:?usage: build-images.sh <tag> [service...]}
shift
registry=${REGISTRY:-localhost:5000}

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
known=$(scripts/services.sh)
services=${*:-$known}

for name in $services; do
  printf '%s\n' "$known" | grep -qxF -- "$name" || { echo "unknown service: $name" >&2; exit 1; }
done

for name in $services; do
  image="$registry/mbr-$name:$tag"
  echo "==> $image"
  docker build -f deploy/docker/Dockerfile \
    --build-arg PACKAGE="$name-app" --build-arg BIN="$name" -t "$image" .
  [ "${PUSH:-1}" = 0 ] || docker push "$image"
done
