#!/usr/bin/env bash
# Build every Linux release artifact (tarball, both AppImages, .deb, .rpm, .pkg.tar.zst) inside
# the Ubuntu 24.04 build container, so the glibc/GTK floor never creeps up. Needs Docker.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
IMAGE=anybridge-build:24.04
echo "==> build container (cached after the first run)"
docker build -q -t "$IMAGE" packaging/docker >/dev/null
mkdir -p target/container/cargo-registry dist
echo "==> Linux artifacts"
docker run --rm --user "$(id -u):$(id -g)" -e HOME=/tmp \
    -v "$ROOT:/src" -v "$ROOT/target/container/cargo-registry:/opt/cargo/registry" \
    "$IMAGE" /src/scripts/build-linux.sh
