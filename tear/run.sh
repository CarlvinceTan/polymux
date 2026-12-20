#!/bin/sh
# Build once, then run as many isolated trials or replays as needed.
#   tear/run.sh build [--plant-bug]   build the Rust server (and the chat-race host crate)
#   tear/run.sh [tear test options]   run the Rust chat-race model against the built server
# The server worker (`polymux-runtime`, Octet) is copied from POLYMUX_RUNTIME_BIN if set; otherwise
# apps/rust/runtime/build.sh builds it, which clones and compiles Octet and is large: check disk first.
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
out="$root/.build/tear"
export CARGO_TARGET_DIR="$root/.build/rust/target" CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0
export POLYMUX_TEAR_SERVER="$out/polymux"
export POLYMUX_TEAR_SERVER_BUG="$out/retry-collides"
host="$CARGO_TARGET_DIR/debug/polymux-tear"

server() { # server <manifest dir> <output binary>
    SHA=$(git -C "$root" rev-parse HEAD 2>/dev/null || echo unknown)
    POLYMUX_BUILD_SHA="$SHA" cargo build --locked --manifest-path "$1/Cargo.toml"
    cp "$CARGO_TARGET_DIR/debug/polymux-server-fixture" "$2"
}

if [ "${1:-}" = build ]; then
    mkdir -p "$out"
    server "$root/apps/rust/server" "$out/polymux"
    if [ -n "${POLYMUX_RUNTIME_BIN:-}" ]; then
        cp "$POLYMUX_RUNTIME_BIN" "$out/polymux-runtime"
    else
        cp "$(sh "$root/apps/rust/runtime/build.sh" "$root/.build/octet")" "$out/polymux-runtime"
    fi
    cargo build --locked --manifest-path "$root/tear/server/Cargo.toml"
    if [ "${2:-}" = --plant-bug ]; then
        # Keep the mutant out of the working tree and out of the normal server path.
        git -C "$root" diff --quiet HEAD -- apps/rust || {
            echo "Commit Rust changes before comparing with a mutant of HEAD" >&2
            exit 1
        }
        trial=$(mktemp -d "${TMPDIR:-/tmp}/polymux-tear.XXXXXX")
        trap 'rm -rf "$trial"' EXIT
        git -C "$root" archive HEAD apps/rust | tar -x -C "$trial"
        git -C "$trial" apply "$root/tear/bugs/retry-collides.patch"
        server "$trial/apps/rust/server" "$out/retry-collides"
        # Rebuild the real server so the shared target holds the unmodified one.
        cargo build --locked --manifest-path "$root/apps/rust/server/Cargo.toml"
    fi
    exit 0
fi
[ -x "$host" ] && [ -x "$POLYMUX_TEAR_SERVER" ] || {
    echo "Run tear/run.sh build first" >&2
    exit 2
}
exec tear test --host "\"$host\"" --test chats "$@"
