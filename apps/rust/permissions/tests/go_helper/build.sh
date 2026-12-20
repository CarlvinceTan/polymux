#!/bin/sh
# Builds the Go classifier the differential test compares against, from the last Go version of the
# plugin. Usage: build.sh OUT [REF]. Then: POLYMUX_PERMISSIONS_GO=OUT cargo test --test differential
set -eu
out=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
ref=${2:-golang}
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
for f in rules.go shell.go; do git show "$ref:plugins/permissions/$f" >"$work/$f"; done
cp "$here/helper_main.go.txt" "$work/helper_main.go"
cd "$work"
printf 'module helper\n\ngo 1.27\n\nrequire mvdan.cc/sh/v3 v3.14.1\n' >go.mod
GOFLAGS=-mod=mod go build -o "$out" .
