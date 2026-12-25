#!/usr/bin/env bash
# Build the container image and make sure that it starts. Usage: build-image.sh TAG
set -euo pipefail
tag=${1:?missing image tag}
cd "$(dirname "$0")/../.."
docker build --pull --tag "$tag" .
container=$(docker run --detach --publish 127.0.0.1::8787 "$tag")
trap 'docker rm --force --volumes "$container" >/dev/null' EXIT
address=$(docker port "$container" 8787/tcp | head -1)
curl --retry 20 --retry-delay 1 --retry-all-errors -fsS "http://$address/healthz" >/dev/null ||
    { docker logs "$container" >&2; exit 1; }
echo "$tag starts"
