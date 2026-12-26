#!/bin/sh
# Build one plugin's package. Usage: plugins/scripts/package.sh <plugin> [out dir]
# POLYMUX_PLUGIN_TARGET names the target (default: this machine's os-arch).
# Each plugin's service builds with cargo (scripts/rust-build.sh).
# POLYMUX_PLUGIN_BINARIES is a folder whose files ship in bin/ beside the service.
set -eu
ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
NAME=${1:?usage: plugins/scripts/package.sh <plugin> [out dir]}
OUT=${2:-$ROOT/../dist/plugins/$NAME}
[ -f "$ROOT/$NAME/plugin.json" ] || { echo "No plugin named $NAME." >&2; exit 2; }
# Windows may have only `python`, whose output ends lines with CRLF; its `python3`
# can be a Store placeholder that fails.
if python3 -c '' 2>/dev/null; then PY=python3; else PY=python; fi
VERSION=$($PY -c "import json,sys;print(json.load(open(sys.argv[1]))['version'])" "$ROOT/$NAME/plugin.json" | tr -d '\r')
SERVICE=$($PY -c "import json,sys;print(json.load(open(sys.argv[1]))['service'])" "$ROOT/$NAME/plugin.json" | tr -d '\r')
OS=$(uname -s | tr '[:upper:]' '[:lower:]')
case $OS in mingw* | msys* | cygwin*) OS=windows ;; esac
ARCH=$(uname -m); [ "$ARCH" = x86_64 ] && ARCH=amd64; [ "$ARCH" = aarch64 ] && ARCH=arm64
TARGET=${POLYMUX_PLUGIN_TARGET:-$OS-$ARCH}
STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
mkdir -p "$STAGE/$(dirname "$SERVICE")" "$OUT"
cp "$ROOT/$NAME/plugin.json" "$STAGE/"
PAGE=$($PY -c "import json,sys;print(json.load(open(sys.argv[1])).get('page', ''))" "$ROOT/$NAME/plugin.json" | tr -d '\r')
if [ -n "$PAGE" ]; then
  case "$PAGE" in /*|../*|*/../*|*/..) echo 'The page must stay inside the plugin.' >&2; exit 2 ;; esac
  UI=$(dirname "$PAGE")
  [ "$UI" != "." ] || { echo 'Put the plugin page and its assets in a folder.' >&2; exit 2; }
  [ -f "$ROOT/$NAME/$PAGE" ] || { echo 'The plugin page is missing.' >&2; exit 2; }
  mkdir -p "$STAGE/$UI"
  cp -R "$ROOT/$NAME/$UI/." "$STAGE/$UI/"
fi
$PY -c "import json,sys;print('\n'.join(json.load(open(sys.argv[1])).get('skills',[])))" "$ROOT/$NAME/plugin.json" | tr -d '\r' | while read -r skill; do
  [ -n "$skill" ] || continue
  mkdir -p "$STAGE/$(dirname "$skill")"
  cp "$ROOT/$NAME/$skill" "$STAGE/$skill"
done
# The server runs a Windows package's service as SERVICE.exe.
case $TARGET in windows-*) EXE=.exe ;; *) EXE= ;; esac
"$ROOT/scripts/rust-build.sh" "$NAME" "$STAGE/$SERVICE$EXE" "$TARGET"
if [ -n "${POLYMUX_PLUGIN_BINARIES:-}" ]; then
  find "$POLYMUX_PLUGIN_BINARIES" -maxdepth 1 -type f -exec cp {} "$STAGE/$(dirname "$SERVICE")/" \;
fi
chmod 755 "$STAGE/$(dirname "$SERVICE")"/*
FILE="$OUT/$NAME-$VERSION-$TARGET.tgz"
# Write through stdout: GNU tar on Windows reads "D:\..." as a remote host.
tar -czf - -C "$STAGE" . > "$FILE"
{ shasum -a 256 "$FILE" 2>/dev/null || sha256sum "$FILE"; } | cut -d' ' -f1 > "$FILE.sha256"
echo "$FILE"
