#!/bin/sh
# Scripted-only performance harness for the Rust server.
# Usage: scripts/perf.sh [--smoke] [--write-baseline]
set -eu

SMOKE=0
WRITE_BASELINE=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --smoke) SMOKE=1 ;;
    --write-baseline) WRITE_BASELINE=1 ;;
    -h|--help)
      echo "usage: scripts/perf.sh [--smoke] [--write-baseline]" >&2
      exit 0
      ;;
    *)
      echo "usage: scripts/perf.sh [--smoke] [--write-baseline]" >&2
      exit 2
      ;;
  esac
  shift
done

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
TARGET_DIR=${CARGO_TARGET_DIR:-"$ROOT/apps/rust/server/target"}
mkdir -p "$TARGET_DIR"
TARGET_DIR=$(CDPATH='' cd -- "$TARGET_DIR" && pwd -P)

(
  cd "$ROOT/apps/rust/server"
  export CARGO_TARGET_DIR="$TARGET_DIR"
  export MACOSX_DEPLOYMENT_TARGET=11.0
  cargo build --locked --release >&2
)

BUILT_BIN="$TARGET_DIR/release/polymux-server-fixture"
if [ ! -x "$BUILT_BIN" ]; then
  echo "missing release server binary: $BUILT_BIN" >&2
  exit 1
fi

OCTET_DIR=${POLYMUX_OCTET_DIR:-"$ROOT/.build/octet"}
WORKER_BUILT=$(sh "$ROOT/apps/rust/runtime/build.sh" "$OCTET_DIR" --release)

# The server finds its worker beside itself, so measure a private copy of both.
STAGE="$TARGET_DIR/perf-stage"
mkdir -p "$STAGE"
cp "$BUILT_BIN" "$STAGE/polymux"
cp "$WORKER_BUILT" "$STAGE/polymux-runtime"
SERVER_BIN="$STAGE/polymux"
WORKER_BIN="$STAGE/polymux-runtime"

if [ "$SMOKE" -eq 1 ]; then
  STRESS_SECONDS=${POLYMUX_PERF_STRESS_SECONDS:-2}
else
  STRESS_SECONDS=${POLYMUX_PERF_STRESS_SECONDS:-5}
fi
BENCH_RUNS=${POLYMUX_PERF_BENCH_RUNS:-5}
if [ "$SMOKE" -eq 1 ]; then BENCH_RUNS=1; fi
BENCH_OUT=$(mktemp)
trap 'rm -f "$BENCH_OUT"' EXIT
(
  cd "$ROOT/apps/rust/server"
  export CARGO_TARGET_DIR="$TARGET_DIR"
  i=0
  while [ "$i" -lt "$BENCH_RUNS" ]; do
    cargo bench --locked --bench hotpath --bench lookups >>"$BENCH_OUT"
    i=$((i + 1))
  done
)

if [ "$STRESS_SECONDS" != "0" ]; then
  python3 -B "$ROOT/scripts/stress.py" "$SERVER_BIN" "$WORKER_BIN" "$STRESS_SECONDS" >&2
fi

set -- "$SERVER_BIN" --bench-output "$BENCH_OUT"
if [ "$SMOKE" -eq 1 ]; then
  set -- "$@" --smoke
fi
if [ "$WRITE_BASELINE" -eq 1 ]; then
  set -- "$@" --write-baseline "$ROOT/scripts/perf-baseline.json"
fi
python3 -B "$ROOT/scripts/perf.py" "$@"
