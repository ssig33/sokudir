#!/bin/sh
# Builds dist/sokudir. The same source gives the same bytes on every machine: compiler, linker
# and C library come from the image, whose digest is pinned here, and crates from Cargo.lock.
set -eu
cd "$(dirname "$0")"
image=docker.io/library/rust:1.100.1-slim-bookworm@sha256:e7e97f5b70b6b2ddad4aa07a235d2cf56863618ea254483aebf9e93fbac6f3bc
mkdir -p dist
docker run --rm --platform linux/amd64 --user "$(id -u):$(id -g)" \
    --volume "$PWD:/src:ro" --volume "$PWD/dist:/dist" --workdir /src \
    --env RUSTUP_TOOLCHAIN=1.100.1 --env CARGO_TARGET_DIR=/tmp/target \
    "$image" sh -c 'cargo build --release --locked && cp /tmp/target/release/sokudir /dist/'
sha256sum dist/sokudir
