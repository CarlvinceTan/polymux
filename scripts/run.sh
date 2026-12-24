#!/bin/sh
# Run Polymux on throwaway data. Usage: scripts/run.sh [--watch|--no-watch|--server|--fresh|--fixture <flags>...|--against URL TOKEN_FILE]
# --fresh starts no server: the app runs its own, as a new install does, under a launchd job of this instance's.
# --against starts only the app with a disposable device credential for a loopback server fixture.
# In a terminal it hot reloads when sources change. Elsewhere, or with --no-watch, type r and Enter to rebuild.
# Each run has its own id, data, port, and preferences, so several can run at once.
# Never touches ~/.polymux, the installed Polymux.app, or its preferences.
set -eu
umask 077
watch=0
# Background runs stay still, so another agent's edit never restarts a test.
if [ -t 0 ]; then watch=1; fi
server_only=0
fixture=0
fresh=0
against=
credential=
case ${1:-} in
  "") ;;
  --watch) watch=1; shift ;;
  --no-watch) watch=0; shift ;;
  --server) server_only=1; shift ;;
  --fresh) fresh=1; shift ;;
  --against)
    [ "$#" = 3 ] || { echo 'usage: scripts/run.sh --against LOOPBACK_URL TOKEN_FILE' >&2; exit 2; }
    against=$2; credential=$3; watch=0; shift 3
    command -v testcopy >/dev/null || { echo 'The external app runner requires testcopy.' >&2; exit 2; }
    ;;
  --fixture)
    fixture=1
    shift
    appearance=Light
    for flag in "$@"; do
      case "$flag" in --verify-dark|--tools-dark) appearance=Dark ;; esac
    done
    case ${POLYMUX_VERIFY_APPEARANCE:-${POLYMUX_VERIFY_THEME:-}} in
      light) appearance=Light ;;
      dark) appearance=Dark ;;
    esac
    # The appearance goes first: after an odd number of flags, AppKit pairs its key with a flag and opens its value as a file, so no window appears.
    set -- -AppleInterfaceStyle "$appearance" --verify-fixture "$@"
    ;;
  *) echo "usage: $0 [--watch|--no-watch|--server|--fresh|--fixture <flags>...|--against URL TOKEN_FILE]" >&2; exit 2 ;;
esac
ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
# shellcheck source=lib/server-app.sh
. "$ROOT/scripts/lib/server-app.sh"
if [ "${POLYMUX_E2E:-}" = 1 ]; then
  unset CUA_DRIVER POLYMUX_COMPUTER_HELPERS
else
  # shellcheck source=lib/cua-driver.sh
  . "$ROOT/scripts/lib/cua-driver.sh"
fi
# Share instance numbers even when callers override TMPDIR.
PLATFORM=$(uname -s)
if [ "$PLATFORM" = Darwin ]; then
  BASE=$(getconf DARWIN_USER_TEMP_DIR); BASE=${BASE%/}/polymux-test
else
  [ "$server_only" = 1 ] || { echo 'The app runner requires macOS.' >&2; exit 2; }
  BASE=${TMPDIR:-/tmp}/polymux-test-$(id -u)
fi
# Removes an instance's vault password from the login Keychain; the server names it by its vault
# folder's SHA-256 plus /password.
forget_key() {
  [ ! -f "$1/e2e" ] || return 0
  [ "$PLATFORM" = Darwin ] || return 0
  account=$(printf %s "$1/data/vault" | shasum -a 256 | cut -d' ' -f1)
  /usr/bin/security delete-generic-password -s com.polymux.vault -a "$account/password" >/dev/null 2>&1 || true
  account=$(printf %s "$1/data/plugins/hub/data" | shasum -a 256 | cut -d' ' -f1)
  /usr/bin/security delete-generic-password -s com.polymux.hub -a "$account" >/dev/null 2>&1 || true
}
# Removes an instance's launchd job, if its app started one.
forget_job() {
  launchctl bootout "gui/$(id -u)/com.flarehq.polymux.server.test.${1##*/}" 2>/dev/null || true
}
stop_owned() {
  physical=$(CDPATH='' cd -- "$1" && pwd -P)
  if [ -f "$1/app.testcopy" ] && [ -s "$1/app.pid" ]; then
    pid=$(cat "$1/app.pid")
    executable=$(ps -p "$pid" -o comm= 2>/dev/null || true)
    case "$executable" in "$physical/"*|"$1/"*) testcopy stop "$pid" >/dev/null || return 1 ;; esac
    rm -f "$1/app.pid"
  fi
  for record in "$1"/app.pid "$1"/server.pid "$1"/fixture.pid; do
    [ -f "$record" ] || continue
    pid=$(cat "$record")
    executable=$(ps -p "$pid" -o comm= 2>/dev/null || true)
    case "$executable" in "$physical/"*|"$1/"*) ;; *) continue ;; esac
    kill -TERM "$pid" 2>/dev/null || true
    attempts=0
    while [ "$attempts" -lt 30 ]; do
      executable=$(ps -p "$pid" -o comm= 2>/dev/null || true)
      case "$executable" in "$physical/"*|"$1/"*) ;; *) break ;; esac
      attempts=$((attempts + 1))
      sleep 0.1
    done
    [ "$attempts" -lt 30 ] || kill -KILL "$pid" 2>/dev/null || true
  done
}
# An instance whose run.sh has died (its session ended without Ctrl-C) is stopped and deleted.
mkdir -p "$BASE"
for dir in "$BASE"/[0-9]*; do
  if [ "${POLYMUX_E2E:-}" = 1 ] && [ ! -f "$dir/e2e" ]; then continue; fi
  owner=$(cat "$dir/run.pid" 2>/dev/null) || continue
  kill -0 "$owner" 2>/dev/null && continue
  forget_job "$dir"
  stop_owned "$dir"
  forget_key "$dir"
  defaults delete "com.flarehq.polymux.app.test.${dir##*/}" 2>/dev/null || true
  rm -rf "$dir"
done
# Claim the lowest free number; mkdir is atomic, so parallel runs never share one.
ID=1
if [ "${POLYMUX_E2E:-}" = 1 ]; then ID=10001; fi
until mkdir -p "$BASE" && mkdir "$BASE/$ID" 2>/dev/null; do ID=$((ID + 1)); done
STATE=$BASE/$ID
echo $$ >"$STATE/run.pid"
if [ "${POLYMUX_E2E:-}" = 1 ]; then
  touch "$STATE/e2e"
  # Secrets stay in throwaway files, so a flow never reaches the login Keychain.
  export POLYMUX_KEYCHAIN_BACKEND=file POLYMUX_VAULT_TEST_KEYS="$STATE/vault-keys"
  if [ "$fresh" = 1 ] || [ "${POLYMUX_SERVER_JOB:-}" = 1 ]; then
    export POLYMUX_VAULT_TEST_KEYS="$STATE/data/vault"
  fi
  case ${POLYMUX_E2E_MODEL_PORT:-1} in *[!0-9]*) exit 2 ;; esac
  export POLYMUX_MODEL_URL="http://127.0.0.1:${POLYMUX_E2E_MODEL_PORT:-1}/v1" POLYMUX_MODEL_KEY=unused POLYMUX_MODEL=isolated
fi
BUNDLE=com.flarehq.polymux.app.test.$ID
BUILD_PID=

cleanup() {
  if [ -n "$BUILD_PID" ]; then
    kill -TERM "$BUILD_PID" 2>/dev/null || true
    wait "$BUILD_PID" 2>/dev/null || true
  fi
  # Remove this instance's provider secrets before its server and metadata disappear.
  if [ -z "$against" ] && [ -s "$STATE/data/devices/local-token" ] && [ -n "${ADDRESS:-}" ]; then
    python3 - "$ADDRESS" "$STATE/data/devices/local-token" <<'PY' || true
import json, pathlib, sys, urllib.parse, urllib.request
try:
    headers = {"Authorization": "Bearer " + pathlib.Path(sys.argv[2]).read_text().strip()}
    def call(path, method="GET"):
        request = urllib.request.Request(sys.argv[1] + path, headers=headers, method=method)
        return urllib.request.urlopen(request, timeout=5)
    with call("/providers") as response:
        providers = json.load(response)
    for provider in providers:
        with call("/providers/" + urllib.parse.quote(provider["id"], safe=""), "DELETE"):
            pass
except (OSError, ValueError):
    pass
PY
  fi
  forget_job "$STATE"
  stop_owned "$STATE"
  [ ! -f "$STATE/server.pid" ] || wait "$(cat "$STATE/server.pid")" 2>/dev/null || true
  # Remove only this throwaway instance's vault key, including after a failed flow.
  forget_key "$STATE"
  defaults delete "$BUNDLE" 2>/dev/null || true
  rm -rf "$STATE"
  rmdir "$BASE" 2>/dev/null || true
}

trap cleanup EXIT
trap 'exit 0' INT TERM HUP

mkdir -p "$BASE" "$STATE/data" "$STATE/logs"
PORT=$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
ADDRESS=http://127.0.0.1:$PORT
APP="$STATE/Polymux $ID.app"

if [ -n "$against" ]; then
  ADDRESS=$(python3 - "$against" "$credential" "$STATE/client" <<'PY'
import hashlib, json, pathlib, re, sys
address, token_file, root = sys.argv[1:]
match = re.fullmatch(r"http://127\.0\.0\.1:([1-9][0-9]{0,4})", address)
if not match or int(match[1]) > 65535:
    raise SystemExit("External app fixtures require a literal loopback HTTP origin.")
token = pathlib.Path(token_file).read_text().strip()
if not re.fullmatch(r"[A-Za-z0-9_-]{43}", token):
    raise SystemExit("Expected a disposable paired device credential.")
key = hashlib.sha256(address.encode()).hexdigest()[:32]
folder = pathlib.Path(root) / ("server-" + key)
folder.mkdir(mode=0o700, parents=True)
(folder / "credential.json").write_text(json.dumps({"token": token}))
print(address)
PY
  )
fi

# scripts/e2e.py builds once, so its many instances skip straight to copying the result.
build_server() {
  if [ -n "${POLYMUX_E2E_PREBUILT:-}" ]; then
    cp "$ROOT/.build/e2e-server" "$STATE/polymux"
    if [ -f "$ROOT/.build/e2e-runtime" ]; then cp "$ROOT/.build/e2e-runtime" "$STATE/polymux-runtime"; fi
    return
  fi
  rm -rf "$STATE/server-build"
  (POLYMUX_SERVER_OUT="$STATE/server-build" POLYMUX_SERVER_PROFILE=debug \
    exec python3 "$ROOT/scripts/lib/locked.py" "$STATE/server-build.lock" -- "$ROOT/scripts/build.sh" server) &
  BUILD_PID=$!
  if ! wait "$BUILD_PID"; then BUILD_PID=; return 1; fi
  BUILD_PID=
  mv "$STATE/server-build/polymux" "$STATE/polymux"
  mv "$STATE/server-build/polymux-runtime" "$STATE/polymux-runtime"
  rm -rf "$STATE/server-build"
}

build_app() {
  staged="$STATE/build.app"
  rm -rf "$staged"
  if [ -n "${POLYMUX_E2E_PREBUILT:-}" ]; then
    ditto "${POLYMUX_E2E_APP:-$ROOT/.build/e2e-app/Polymux.app}" "$staged" || return 1
  else
    "$ROOT/scripts/check.sh" macos "$staged" >"$STATE/build.log" 2>&1 &
    BUILD_PID=$!
    if ! wait "$BUILD_PID"; then
      BUILD_PID=
      tail -60 "$STATE/build.log" >&2
      return 1
    fi
    BUILD_PID=
  fi

  # A new install's copy of the server; other instances run theirs from here instead.
  if [ "$fresh" = 1 ]; then
    server_app "$STATE/polymux" "$staged" "$BUNDLE.server" || return 1
  fi
  # POLYMUX_COMPUTER_HELPERS=1 ships what Computer control on this Mac needs, as a release app does.
  if [ "${POLYMUX_COMPUTER_HELPERS:-}" = 1 ]; then
    fetch_cua_driver && computer_helpers "$staged" || return 1
  fi
  # Rename the build so it has its own name, bundle id and preferences.
  PLIST="$staged/Contents/Info.plist"
  /usr/libexec/PlistBuddy -c "Set :CFBundleIdentifier $BUNDLE" "$PLIST" || return 1
  /usr/libexec/PlistBuddy -c "Set :CFBundleName Polymux $ID" "$PLIST" || return 1
  /usr/libexec/PlistBuddy -c "Add :CFBundleDisplayName string Polymux $ID" "$PLIST" 2>/dev/null ||
    /usr/libexec/PlistBuddy -c "Set :CFBundleDisplayName Polymux $ID" "$PLIST" || return 1
  codesign --force --deep --sign - --entitlements "$ROOT/apps/Polymux/Polymux-local.entitlements" "$staged" || return 1
  halt app
  rm -rf "$APP"
  mv "$staged" "$APP"
}

# Stops the named process (server or app) if it is running.
halt() {
  [ -f "$STATE/$1.pid" ] || return 0
  pid=$(cat "$STATE/$1.pid")
  if [ "$1" = app ] && [ -f "$STATE/app.testcopy" ]; then
    testcopy stop "$pid" >/dev/null
    rm -f "$STATE/app.pid"
    return
  fi
  kill "$pid" 2>/dev/null || true
  # The app is launched through open, so it isn't this shell's child to wait for.
  while kill -0 "$pid" 2>/dev/null; do sleep 0.1; done
  rm -f "$STATE/$1.pid"
}

# Model settings come from apps/rust/server/.env so every instance gets the same key.
load_env() {
  [ "${POLYMUX_E2E:-}" != 1 ] || return 0
  [ -f "$ROOT/apps/rust/server/.env" ] || return 0
  set -a; . "$ROOT/apps/rust/server/.env"; set +a
  # The opencode-go endpoint rejects requests without a session header.
  case ${POLYMUX_MODEL_URL:-} in
    *opencode.ai*) echo '{"sessionHeader":"x-opencode-session"}' >"$STATE/data/model.json" ;;
  esac
}

start_server() {
  load_env
  POLYMUX_DATA_DIR="$STATE/data" POLYMUX_LOG_DIR="$STATE/logs" POLYMUX_NO_MDNS=1 POLYMUX_TUNNEL=0 \
    "$STATE/polymux" serve -dev -listen "127.0.0.1:$PORT" -device-listen "127.0.0.1:0" >>"$STATE/server.log" 2>&1 &
  echo $! >"$STATE/server.pid"
  attempts=0
  until [ -s "$STATE/data/devices/local-token" ]; do
    kill -0 "$(cat "$STATE/server.pid")" 2>/dev/null || return 1
    attempts=$((attempts + 1))
    [ "$attempts" -lt 100 ] || { echo "Server credential was not ready" >&2; return 1; }
    sleep 0.1
  done
}

# With POLYMUX_SERVER_JOB, the server runs as a real one does: launchd restarts it when it exits.
start_job() {
  POLYMUX_HOST_LABEL=com.flarehq.polymux.server.test.$ID POLYMUX_HOST_DIR="$STATE/agents" POLYMUX_LISTEN="127.0.0.1:$PORT" \
    POLYMUX_DATA_DIR="$STATE/data" POLYMUX_LOG_DIR="$STATE/logs" POLYMUX_DEV=1 POLYMUX_NO_MDNS=1 POLYMUX_TUNNEL=0 \
    "$STATE/polymux" host install || return 1
  # launchd starts it in the background; callers pair with it straight away.
  attempts=0
  until [ -s "$STATE/data/devices/local-token" ] && curl -fs --max-time 2 -o /dev/null \
    -H "Authorization: Bearer $(cat "$STATE/data/devices/local-token")" "$ADDRESS/health"; do
    attempts=$((attempts + 1))
    [ "$attempts" -lt 300 ] || { echo "Server job was not ready" >&2; return 1; }
    sleep 0.1
  done
}

# open -g asks LaunchServices for a background launch, so the app never takes focus.
start_app() {
  if [ "${POLYMUX_E2E:-}" = 1 ]; then set -- "$@" --verify-e2e; fi
  # A preference, as an argument would override the app when it changes server.
  if [ "$fixture" = 0 ] && [ "$fresh" = 0 ]; then defaults write "$BUNDLE" serverAddress "$ADDRESS"; fi
  # A crashed instance's number gets reused, and macOS would ask the next one to reopen its windows.
  defaults write "$BUNDLE" ApplePersistenceIgnoreState -bool YES
  if [ -n "$against" ]; then
    touch "$STATE/app.testcopy"
    testcopy launch --profile "polymux-external-$ID" --log "$STATE/app.log" \
      --env "POLYMUX_DATA_DIR=$STATE/data" --env "POLYMUX_CLIENT_DIR=$STATE/client" \
      --env "POLYMUX_HOST_DIR=$STATE/agents" \
      -- "$APP/Contents/MacOS/Polymux" "$@" >"$STATE/app.pid"
    return
  fi
  # What a relaunch needs too. The app's job inherits these, which keeps it away from the real one.
  : >"$STATE/app.env"
  if [ "$fresh" = 1 ]; then
    cat >"$STATE/app.env" <<ENV
POLYMUX_HOST_LABEL=com.flarehq.polymux.server.test.$ID
POLYMUX_HOST_DIR=$STATE/agents
POLYMUX_CLIENT_DIR=$STATE/client
POLYMUX_LISTEN=127.0.0.1:$PORT
POLYMUX_LOG_DIR=$STATE/logs
POLYMUX_DEV=1
POLYMUX_NO_MDNS=1
POLYMUX_TUNNEL=0
ENV
    if [ "${POLYMUX_E2E:-}" = 1 ]; then
      printf '%s\n' POLYMUX_E2E=1 POLYMUX_KEYCHAIN_BACKEND=file "POLYMUX_VAULT_TEST_KEYS=$POLYMUX_VAULT_TEST_KEYS" >>"$STATE/app.env"
    fi
  fi
  # Each app.env line becomes its own --env argument, so the split is intended.
  # shellcheck disable=SC2046
  open -g -n --env POLYMUX_DATA_DIR="$STATE/data" $(sed 's/^/--env /' "$STATE/app.env") --stdout "$STATE/app.log" --stderr "$STATE/app.log" \
    "$APP" --args "$@"
  attempts=0
  until pid=$(pgrep -nf "$APP/Contents/MacOS/Polymux"); do
    attempts=$((attempts + 1))
    [ "$attempts" -lt 100 ] || { echo "The app did not start" >&2; return 1; }
    sleep 0.1
  done
  echo "$pid" >"$STATE/app.pid"
}

# Fingerprints every file under the given paths, so edits, additions and deletions all count.
fingerprint() {
  if [ "$PLATFORM" = Darwin ]; then format='-f'; template='%m %z %N'
  else format='-c'; template='%Y %s %n'; fi
  find "$@" -type f -not -path '*/.build/*' -not -path '*/target/*' -not -path '*/xcuserdata/*' -not -name '.DS_Store' \
    -exec stat "$format" "$template" {} + 2>/dev/null | sort | cksum
}

# True when the files under the paths differ from the saved fingerprint; saves the new one.
changed() {
  stamp=$1; shift
  now=$(fingerprint "$@")
  [ "$now" != "$(cat "$stamp" 2>/dev/null)" ] || return 1
  echo "$now" >"$stamp"
}

if [ -z "$against" ]; then
  if [ "$fixture" = 0 ]; then build_server; fi
  if [ -n "${POLYMUX_SERVER_JOB:-}" ]; then start_job
  elif [ "$fixture" = 0 ] && [ "$fresh" = 0 ]; then start_server; fi
fi
if [ "$server_only" = 0 ]; then build_app; start_app "$@"; fi

echo "Polymux $ID running"
if [ -n "$against" ]; then echo "  server: $ADDRESS  (external fixture)"
elif [ "$fixture" = 0 ]; then echo "  server: $ADDRESS  (binary: $STATE/polymux)"; fi
echo "  data:   $STATE/data"
echo "  logs:   $STATE/logs, $STATE/server.log, $STATE/app.log"
if [ -n "$against" ]; then
  echo "Type a, then Enter to rebuild the app."
elif [ "$watch" = 1 ]; then
  echo "Watching for changes."
else
  echo "Type r (both), s (server), or a (app), then Enter to rebuild."
fi
echo "Press Ctrl-C to stop and delete it."

fingerprint "$ROOT/apps/rust" >"$STATE/server.stamp"
fingerprint "$ROOT/apps/Polymux" "$ROOT/packages" "$ROOT/Package.swift" >"$STATE/app.stamp"
input=1
while :; do
  if [ "$watch" = 1 ]; then
    sleep 1
  elif [ "$input" = 1 ]; then
    command=
    if ! IFS= read -r command; then input=0; fi
    case "$command" in r|s|a) ;; *) continue ;; esac
  else
    sleep 1
    continue
  fi
  if [ -z "$against" ] && [ "$fixture" = 0 ] && { [ "$watch" = 1 ] || [ "$command" != a ]; } && \
    { [ "$watch" = 0 ] || changed "$STATE/server.stamp" "$ROOT/apps/rust"; }; then
    echo "Rebuilding server"
    if build_server; then halt server; start_server; echo "Server restarted"; else echo "Server build failed; fix it and reload again"; fi
  fi
  if [ "$server_only" = 0 ] && { [ "$watch" = 1 ] || [ "$command" != s ]; } && \
    { [ "$watch" = 0 ] || changed "$STATE/app.stamp" "$ROOT/apps/Polymux" "$ROOT/packages" "$ROOT/Package.swift"; }; then
    echo "Rebuilding app"
    if build_app; then start_app "$@"; echo "App relaunched"; else echo "App build failed; fix it and reload again"; fi
  fi
done
