#!/bin/sh
# Build one plugin's package. Usage: plugins/scripts/package.sh <plugin> [out dir]
# POLYMUX_PLUGIN_TARGET names the target (default: this machine's os-arch).
# Rust plugins build with cargo (scripts/rust-build.sh); the rest are Go programs.
# POLYMUX_PLUGIN_BINARIES is a folder whose files ship in bin/ beside the service.
set -eu
ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
NAME=${1:?usage: plugins/scripts/package.sh <plugin> [out dir]}
OUT=${2:-$ROOT/../dist/plugins/$NAME}
[ -f "$ROOT/$NAME/plugin.json" ] || { echo "No plugin named $NAME." >&2; exit 2; }
VERSION=$(python3 -c "import json,sys;print(json.load(open(sys.argv[1]))['version'])" "$ROOT/$NAME/plugin.json")
SERVICE=$(python3 -c "import json,sys;print(json.load(open(sys.argv[1]))['service'])" "$ROOT/$NAME/plugin.json")
OS=$(uname -s | tr '[:upper:]' '[:lower:]')
ARCH=$(uname -m); [ "$ARCH" = x86_64 ] && ARCH=amd64; [ "$ARCH" = aarch64 ] && ARCH=arm64
TARGET=${POLYMUX_PLUGIN_TARGET:-$OS-$ARCH}
STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
mkdir -p "$STAGE/$(dirname "$SERVICE")" "$OUT"
cp "$ROOT/$NAME/plugin.json" "$STAGE/"
PAGE=$(python3 -c "import json,sys;print(json.load(open(sys.argv[1])).get('page', ''))" "$ROOT/$NAME/plugin.json")
if [ -n "$PAGE" ]; then
  case "$PAGE" in /*|../*|*/../*|*/..) echo 'The page must stay inside the plugin.' >&2; exit 2 ;; esac
  UI=$(dirname "$PAGE")
  [ "$UI" != "." ] || { echo 'Put the plugin page and its assets in a folder.' >&2; exit 2; }
  [ -f "$ROOT/$NAME/$PAGE" ] || { echo 'The plugin page is missing.' >&2; exit 2; }
  mkdir -p "$STAGE/$UI"
  cp -R "$ROOT/$NAME/$UI/." "$STAGE/$UI/"
fi
python3 -c "import json,sys;print('\n'.join(json.load(open(sys.argv[1])).get('skills',[])))" "$ROOT/$NAME/plugin.json" | while read -r skill; do
  [ -n "$skill" ] || continue
  mkdir -p "$STAGE/$(dirname "$skill")"
  cp "$ROOT/$NAME/$skill" "$STAGE/$skill"
done
case $NAME in
  canvas | computer-use | context | opentunnel | permissions | tailscale) "$ROOT/scripts/rust-build.sh" "$NAME" "$STAGE/$SERVICE" "$TARGET" ;;
  *) (cd "$ROOT" && GOWORK=off CGO_ENABLED=0 go build -trimpath -o "$STAGE/$SERVICE" "./$NAME") ;;
esac
if [ -n "${POLYMUX_PLUGIN_BINARIES:-}" ]; then
  find "$POLYMUX_PLUGIN_BINARIES" -maxdepth 1 -type f -exec cp {} "$STAGE/$(dirname "$SERVICE")/" \;
fi
chmod 755 "$STAGE/$(dirname "$SERVICE")"/*
FILE="$OUT/$NAME-$VERSION-$TARGET.tgz"
tar -czf "$FILE" -C "$STAGE" .
shasum -a 256 "$FILE" | cut -d' ' -f1 > "$FILE.sha256"
echo "$FILE"
