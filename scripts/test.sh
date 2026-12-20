#!/bin/sh
# Run tests. Usage: scripts/test.sh [server|go|packages|plugins|plugins-rust|swift|tools|all] [test args...]
set -eu
ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
TARGET=${1:-all}
[ $# -gt 0 ] && shift

server() { (cd "$ROOT/apps/rust/server" && cargo test --locked "$@"); }
# The Go reference server and parity evals still live beside the Rust server.
go_server() { (cd "$ROOT/apps/server" && go test -tags sqlite_fts5 "${@:-./...}"); }
package_tests() {
  for package in runtime memory search vault; do
    (cd "$ROOT/packages/$package" && GOWORK=off go test "${@:-./...}")
  done
}
plugin_tests() { (cd "$ROOT/plugins" && GOWORK=off go test "${@:-./...}"); }
rust_plugin_tests() {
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
  go) go_server "$@" ;;
  packages) package_tests "$@" ;;
  plugins) plugin_tests "$@" ;;
  plugins-rust) rust_plugin_tests "$@" ;;
  swift) swift_tests "$@" ;;
  tools) tool_tests ;;
  all)
    [ $# = 0 ] || { echo 'Choose server, go, packages, plugins, plugins-rust or swift when passing test arguments.' >&2; exit 2; }
    server; go_server; package_tests; plugin_tests; rust_plugin_tests; swift_tests; tool_tests ;;
  *) echo "usage: $0 [server|go|packages|plugins|plugins-rust|swift|tools|all] [test args...]" >&2; exit 2 ;;
esac
