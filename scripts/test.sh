#!/bin/sh
# Run tests. Usage: scripts/test.sh [server|plugins|swift|tools|all] [test args...]
set -eu
ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
TARGET=${1:-all}
[ $# -gt 0 ] && shift

server() { (cd "$ROOT/apps/rust/server" && cargo test --locked "$@"); }
plugin_tests() {
  for package in plugins permissions canvas; do
    (cd "$ROOT/apps/rust/$package" && cargo test --locked "$@")
  done
}
swift_tests() { (cd "$ROOT" && swift test "$@"); }
tool_tests() {
  for test in "$ROOT"/scripts/*_test.py; do
    basename "$test"
    python3 -B "$test"
  done
  python3 -B "$ROOT/scripts/docs_check.py"
}

case "$TARGET" in
  server) server "$@" ;;
  plugins) plugin_tests "$@" ;;
  swift) swift_tests "$@" ;;
  tools) tool_tests ;;
  all)
    [ $# = 0 ] || { echo 'Choose server, plugins or swift when passing test arguments.' >&2; exit 2; }
    server; plugin_tests; swift_tests; tool_tests ;;
  *) echo "usage: $0 [server|plugins|swift|tools|all] [test args...]" >&2; exit 2 ;;
esac
