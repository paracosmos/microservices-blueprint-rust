#!/usr/bin/env sh
# Builds one image per service from deploy/docker/Dockerfile and pushes them.
# Used by scripts/k8s/deploy.sh and deploy/jenkins/Jenkinsfile.
#
#   REGISTRY=localhost:5000 scripts/ci/build-images.sh <tag> [service...]
#   PUSH=0 builds without pushing (scripts/e2e/images.sh, the fly workflow).
#   services: user board (default: all). The edge proxy is Envoy: Kubernetes
#   uses Envoy Gateway's image, fly.io builds deploy/envoy.
set -eu

tag=${1:?usage: build-images.sh <tag> [service...]}
shift
registry=${REGISTRY:-localhost:5000}
services=${*:-user board}

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"

for name in $services; do
  case "$name" in
    user)    package=user-app;  bin=user ;;
    board)   package=board-app; bin=board ;;
    *) echo "unknown service: $name" >&2; exit 1 ;;
  esac
  image="$registry/mbr-$name:$tag"
  echo "==> $image"
  docker build -f deploy/docker/Dockerfile \
    --build-arg PACKAGE="$package" --build-arg BIN="$bin" -t "$image" .
  [ "${PUSH:-1}" = 0 ] || docker push "$image"
done
