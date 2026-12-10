#!/bin/sh
set -eu

if [ "$#" -ne 1 ]; then
    echo "usage: sh apps/rust/runtime/build.sh BUILD_DIRECTORY" >&2
    exit 2
fi

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
mkdir -p -- "$1"
build=$(CDPATH='' cd -- "$1" && pwd -P)
source="$build/octet"
revision=ac07781a0019e8989f453b54276d50f516d80b50

if [ ! -d "$source/.git" ]; then
    git clone --depth 1 --branch v0.10.7 https://github.com/skaft-software/octet.git "$source" >&2
fi
if [ "$(git -C "$source" rev-parse HEAD)" != "$revision" ]; then
    echo "expected Octet $revision in $source" >&2
    exit 1
fi
if [ -n "$(git -C "$source" ls-files --others --exclude-standard)" ]; then
    echo "Octet source has untracked files; use a fresh build directory" >&2
    exit 1
fi

if git -C "$source" diff --quiet HEAD; then
    git -C "$source" apply --unidiff-zero "$here/octet.patch"
elif ! git -C "$source" -c core.abbrev=7 diff --unified=0 --no-ext-diff --no-color --no-renames HEAD |
    cmp -s - "$here/octet.patch"; then
    echo "Octet source differs from the pinned patch; use a fresh build directory" >&2
    exit 1
fi

mkdir -p "$source/crates/polymux-runtime/src"
cp "$here/Cargo.toml" "$source/crates/polymux-runtime/Cargo.toml"
cp "$here"/src/*.rs "$source/crates/polymux-runtime/src/"
mkdir -p "$source/crates/polymux-runtime/tests"
cp "$here"/tests/*.json "$source/crates/polymux-runtime/tests/"
export CARGO_TARGET_DIR="$build/target"
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0
cargo build --locked --manifest-path "$source/Cargo.toml" -p polymux-runtime >&2
printf '%s\n' "$CARGO_TARGET_DIR/debug/polymux-runtime"
