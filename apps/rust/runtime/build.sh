#!/bin/sh
set -eu

profile=debug
case "$#" in
  1) ;;
  2) [ "$2" = --release ] || { echo "usage: sh apps/rust/runtime/build.sh BUILD_DIRECTORY [--release]" >&2; exit 2; }; profile=release ;;
  *) echo "usage: sh apps/rust/runtime/build.sh BUILD_DIRECTORY [--release]" >&2; exit 2 ;;
esac

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
mkdir -p -- "$1"
build=$(CDPATH='' cd -- "$1" && pwd -P)
source="$build/octet"
revision=2c81345628f64020e8f8f6f5f4d2dff70d1d7a42

if [ ! -d "$source/.git" ]; then
    git clone --depth 1 --branch v0.10.10 https://github.com/skaft-software/octet.git "$source" >&2
fi
if [ "$(git -C "$source" rev-parse HEAD)" != "$revision" ]; then
    echo "expected Octet $revision in $source" >&2
    exit 1
fi
if [ -n "$(git -C "$source" ls-files --others --exclude-standard -- . ':(exclude)crates/polymux-runtime')" ]; then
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

# Copy only changed files: a fresh mtime alone makes cargo rebuild the crate.
sync() {
    dir=$1
    shift
    for file; do
        cmp -s "$file" "$dir/${file##*/}" || cp "$file" "$dir/"
    done
}
crate="$source/crates/polymux-runtime"
mkdir -p "$crate/src" "$crate/tests"
. "$here/mirror.sh"
mirror "$crate/src" "$here"/src/*.rs
mirror "$crate/tests" "$here"/tests/*.json
sync "$crate" "$here/Cargo.toml"
sync "$crate/src" "$here"/src/*.rs
sync "$crate/tests" "$here"/tests/*.json
export CARGO_TARGET_DIR="$build/target"
export MACOSX_DEPLOYMENT_TARGET=11.0
if [ "$profile" = release ]; then
    cargo build --locked --release --manifest-path "$source/Cargo.toml" -p polymux-runtime >&2
else
    export CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0
    cargo build --locked --manifest-path "$source/Cargo.toml" -p polymux-runtime >&2
fi
case "$(uname -s)" in MINGW* | MSYS* | CYGWIN*) suffix=.exe ;; *) suffix= ;; esac
printf '%s\n' "$CARGO_TARGET_DIR/$profile/polymux-runtime$suffix"
