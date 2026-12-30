#!/usr/bin/env bash
# Build the Rust core for Android and generate Kotlin bindings.
# Usage: build-android-rust.sh <jniLibs out dir> <kotlin out dir> [debug|release]
set -euo pipefail
JNI_OUT=$1
KT_OUT=$2
PROFILE=${3:-release}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
export PATH="$HOME/.cargo/bin:$PATH"
# Keep build-machine paths (home directory, user name) out of the shipped binaries.
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo --remap-path-prefix=$ROOT=/anybridge"
export CFLAGS="${CFLAGS:-} -ffile-prefix-map=${CARGO_HOME:-$HOME/.cargo}=/cargo"   # bundled C (libopus)
export CXXFLAGS="${CXXFLAGS:-} -ffile-prefix-map=${CARGO_HOME:-$HOME/.cargo}=/cargo"
: "${ANDROID_HOME:=/opt/android-sdk}"
if [[ -z "${ANDROID_NDK_HOME:-}" ]]; then
  ANDROID_NDK_HOME=$(ls -d "$ANDROID_HOME"/ndk/* | sort -V | tail -1)
fi
export ANDROID_NDK_HOME
cd "$ROOT"
FLAGS=()
[[ "$PROFILE" == release ]] && FLAGS+=(--release)
cargo ndk -t arm64-v8a -P 29 -o "$JNI_OUT" build "${FLAGS[@]}" -p anybridge-ffi --lib
# Bindings are generated from a host build of the same crate (metadata is identical).
cargo build -q -p anybridge-ffi --lib
rm -rf "$KT_OUT"
cargo run -q -p anybridge-ffi --bin uniffi-bindgen -- generate \
  --library target/debug/libanybridge_ffi.so --language kotlin --out-dir "$KT_OUT" --no-format
