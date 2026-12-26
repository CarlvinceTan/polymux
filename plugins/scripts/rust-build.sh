#!/bin/sh
# Build a first-party plugin's service with cargo. Usage: plugins/scripts/rust-build.sh <plugin> <output file> [os-arch]
# os-arch (such as darwin-arm64 or linux-amd64) defaults to this machine; CARGO_TARGET_DIR is honoured.
set -eu
ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
NAME=${1:?usage: plugins/scripts/rust-build.sh <plugin> <output file> [os-arch]}
OUT=${2:?usage: plugins/scripts/rust-build.sh <plugin> <output file> [os-arch]}
case $NAME in
  canvas) MANIFEST=$ROOT/apps/rust/canvas/Cargo.toml ;;
  permissions) MANIFEST=$ROOT/apps/rust/permissions/Cargo.toml ;;
  computer-use | context | imessage | opentunnel | tailscale) MANIFEST=$ROOT/apps/rust/plugins/Cargo.toml ;;
  *) echo "No Rust build for $NAME." >&2; exit 2 ;;
esac
case ${3:-} in
  "") TRIPLE= ;;
  darwin-arm64) TRIPLE=aarch64-apple-darwin ;;
  darwin-amd64) TRIPLE=x86_64-apple-darwin ;;
  linux-arm64) TRIPLE=aarch64-unknown-linux-gnu ;;
  linux-amd64) TRIPLE=x86_64-unknown-linux-gnu ;;
  windows-arm64) TRIPLE=aarch64-pc-windows-msvc ;;
  windows-amd64) TRIPLE=x86_64-pc-windows-msvc ;;
  *) echo "No Rust target for $3." >&2; exit 2 ;;
esac
# Windows programs end in .exe, built for Windows or on it.
case "${3:-}:$(uname -s)" in windows-*:* | :MINGW* | :MSYS* | :CYGWIN*) EXE=.exe ;; *) EXE= ;; esac
# A target that is this machine's own builds into the plain release folder.
if [ "$TRIPLE" = "$(rustc -vV | sed -n 's/^host: //p')" ]; then TRIPLE=; fi
export MACOSX_DEPLOYMENT_TARGET=11.0
cargo build --locked --release --manifest-path "$MANIFEST" -p "polymux-$NAME" ${TRIPLE:+--target "$TRIPLE"}
BUILT=${CARGO_TARGET_DIR:-$(dirname "$MANIFEST")/target}/${TRIPLE:+$TRIPLE/}release/polymux-$NAME$EXE
mkdir -p "$(dirname "$OUT")"
cp "$BUILT" "$OUT"
