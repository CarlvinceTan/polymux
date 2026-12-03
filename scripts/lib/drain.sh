# shellcheck shell=sh
# Source from an installer after building, before stopping or replacing the server.
DRAIN_ID=
DRAIN_BINARY=
DRAIN_URL=
DRAIN_PID=
DRAIN_STOPPED=0

drain_server() {
  DRAIN_BINARY=$1
  DRAIN_URL=$2
  [ -f "$PLIST" ] || return 0
  DRAIN_PID=$(launchctl print "$DOMAIN/$LABEL" 2>/dev/null | awk '$1 == "pid" { print $3 }')
  [ -n "$DRAIN_PID" ] || { echo 'Cannot confirm the existing server process; no update applied.' >&2; return 1; }
  "$DRAIN_BINARY" drain --url "$DRAIN_URL" --status >/dev/null || return 1
  drain_id=$(uuidgen) || return 1
  echo "Update identity: $drain_id" >&2
  # The CLI owns cleanup until the installer can confirm a seal on this PID.
  "$DRAIN_BINARY" drain --url "$DRAIN_URL" --id "$drain_id" || return 1
  current=$(launchctl print "$DOMAIN/$LABEL" 2>/dev/null | awk '$1 == "pid" { print $3 }')
  [ "$current" = "$DRAIN_PID" ] || { echo 'Server changed while draining; no update applied.' >&2; return 1; }
  DRAIN_ID=$drain_id
}

verify_server() {
  expected=$("$DRAIN_BINARY" version) || return 1
  attempts=0
  set --
  if [ -n "$DRAIN_ID" ]; then set -- --ready; fi
  until "$DRAIN_BINARY" drain --url "$DRAIN_URL" --status --build "$expected" "$@" >/dev/null 2>&1; do
    attempts=$((attempts + 1))
    [ "$attempts" -lt 30 ] || { echo 'Candidate health failed; admission remains paused.' >&2; return 1; }
    sleep 1
  done
  stable=$(launchctl print "$DOMAIN/$LABEL" 2>/dev/null | awk '$1 == "pid" { print $3 }')
  [ -n "$stable" ] || return 1
  sample=0
  while [ "$sample" -lt 5 ]; do
    sleep 3
    current=$(launchctl print "$DOMAIN/$LABEL" 2>/dev/null | awk '$1 == "pid" { print $3 }')
    [ "$stable" = "$current" ] || return 1
    "$DRAIN_BINARY" drain --url "$DRAIN_URL" --status --build "$expected" "$@" >/dev/null || return 1
    sample=$((sample + 1))
  done
}

# Once stopped, leave admission paused until authenticated health succeeds.
resume_drain() {
  if [ -n "$DRAIN_ID" ]; then
    "$DRAIN_BINARY" drain --url "$DRAIN_URL" --id "$DRAIN_ID" --cancel || return 1
  fi
  DRAIN_ID=
}

cancel_drain() {
  if [ "$DRAIN_STOPPED" = 0 ] && [ -n "$DRAIN_ID" ]; then
    current=$(launchctl print "$DOMAIN/$LABEL" 2>/dev/null | awk '$1 == "pid" { print $3 }')
    if [ -z "$DRAIN_PID" ] || [ "$current" != "$DRAIN_PID" ]; then
      echo 'Server changed; admission was not resumed automatically.' >&2
      return
    fi
    resume_drain || echo "Could not confirm admission resumed. Inspect status; retry with: $DRAIN_BINARY drain --url $DRAIN_URL --id $DRAIN_ID --cancel" >&2
  fi
}

# Observe the instance, then confirm its seal without ever cancelling on failure.
confirm_rollback_seal() (
  token=$(cat "$1") || exit 1
  case "$token" in ''|*[!A-Za-z0-9_-]*) exit 1 ;; esac
  [ "${#token}" = 43 ] || exit 1
  case "$DRAIN_ID" in ''|*[!A-Za-z0-9_-]*) exit 1 ;; esac
  [ "${#DRAIN_ID}" -ge 16 ] && [ "${#DRAIN_ID}" -le 128 ] || exit 1
  newline='
'
  probe() {
    printf 'Authorization: Bearer %s\n' "$token" |
      curl -qfsS --noproxy '*' --max-time 5 --header @- --write-out '\n%{http_code}' "$@" "$DRAIN_URL/maintenance"
  }
  reply=$(probe) || exit 1
  [ "${reply##*"$newline"}" = 200 ] || exit 1
  reply=${reply%"$newline"*}
  field() { printf '%s' "$reply" | plutil -extract "$1" raw -expect "$2" -o - -; }
  instance=$(field instance string) || exit 1
  [ -n "$instance" ] || exit 1
  reply=$(probe --header 'Content-Type: application/json' \
    --data "{\"id\":\"$DRAIN_ID\",\"action\":\"confirm\"}") || exit 1
  [ "${reply##*"$newline"}" = 200 ] || exit 1
  reply=${reply%"$newline"*}
  [ "$(field state string)" = ready ] && [ "$(field active integer)" = 0 ] &&
    [ "$(field blocked integer)" = 0 ] && [ "$(field instance string)" = "$instance" ]
)

# Older Go binaries open a fresh model conversation for an Octet pointer.
confirm_rollback_transcripts() (
  db="$1/polymux.db"
  if [ -f "$db" ] && result=$(/usr/bin/sqlite3 -batch -bail -readonly -init /dev/null -noheader -list "$db" "
    SELECT EXISTS(
      SELECT 1 FROM sessions WHERE path GLOB 'octet:*' OR path GLOB 'octet-pending:*'
      UNION ALL
      SELECT 1 FROM group_sessions WHERE path GLOB 'octet:*' OR path GLOB 'octet-pending:*'
    );"); then
    case "$result" in
      0) exit 0 ;;
      1) echo 'Cannot restore the previous binary over Octet transcripts; leave admission paused and recover with Rust.' >&2; exit 1 ;;
    esac
  fi
  echo "Cannot verify transcript compatibility in $db; do not replace the binary." >&2
  exit 1
)

rollback_server() (
  previous=$1 installed=$2 data=$3 DRAIN_URL=$4
  [ -f "$previous" ] || return 1
  DRAIN_ID=$(cat "$data/maintenance" 2>/dev/null) || return 1
  DRAIN_BINARY=$previous
  POLYMUX_TOKEN_FILE="$data/devices/local-token"
  export POLYMUX_TOKEN_FILE
  target="$DOMAIN/$LABEL"
  if job=$(launchctl print "$target" 2>&1); then
    candidate_pid=$(printf '%s\n' "$job" | awk '$1 == "pid" { print $3 }')
    [ -n "$candidate_pid" ] || { echo 'Cannot identify the running server; rollback did not stop it.' >&2; return 1; }
    confirm_rollback_seal "$POLYMUX_TOKEN_FILE" || { echo 'Cannot confirm the rollback seal; the server was not stopped.' >&2; return 1; }
    confirm_rollback_transcripts "$data" || return 1
    job=$(launchctl print "$target") || return 1
    current=$(printf '%s\n' "$job" | awk '$1 == "pid" { print $3 }')
    [ "$candidate_pid" = "$current" ] || { echo 'Server process changed; rollback did not stop it.' >&2; return 1; }
    launchctl bootout "$target" || return 1
    attempts=0
    while job=$(launchctl print "$target" 2>&1); do
      attempts=$((attempts + 1))
      [ "$attempts" -lt 50 ] || return 1
      sleep 0.2
    done
  else
    # A failed inspection is not proof that the candidate stopped.
    case "$job" in *"Could not find service"*) ;; *) return 1 ;; esac
    probe=0
    curl -qs --noproxy '*' -o /dev/null --max-time 2 "$DRAIN_URL/health" || probe=$?
    [ "$probe" = 7 ] || return 1 # Connection refused, not a timeout or an HTTP error.
  fi
  case "$job" in *"Could not find service"*) ;; *) return 1 ;; esac
  confirm_rollback_transcripts "$data" || return 1
  if ! current_id=$(cat "$data/maintenance" 2>/dev/null) || [ "$current_id" != "$DRAIN_ID" ]; then
    echo 'Rollback seal changed; the previous binary was not installed. Recover using the current binary.' >&2
    return 1
  fi
  install -S -m 0755 "$previous" "$installed" || return 1
  launchctl bootstrap "$DOMAIN" "$PLIST" || return 1
  verify_server && resume_drain
)
