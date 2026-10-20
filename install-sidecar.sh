#!/usr/bin/env bash
# Installs a new, launchd-supervised chassis sidecar on this Mac, joined to
# the same root document as the existing local fleet (4939/4949/4950).
#
# Usage: ./install-sidecar.sh [port] [root-source-host:port]
#   port               - defaults to 4919 (unused by any local sidecar;
#                         matches the gateway's own internal port, chosen
#                         for consistency with that reference deployment -
#                         this new instance runs on a different *machine*
#                         so there is no actual conflict).
#   root-source-host:port - an already-running, reachable sidecar to pull
#                         today's root-document ticket from. Defaults to
#                         127.0.0.1:4939.
#
# What this does NOT do: start at login/boot (RunAtLoad is false - you
# start it yourself, same workflow as the existing three), or require any
# manual re-import afterward (BOTTOM_UP_ROOT_TICKET is baked permanently
# into the launchd job's environment - re-importing an already-known
# namespace on every restart is idempotent and cheap, see
# join_root_document in src/main.rs).
#
# Stopping it for real: `launchctl bootout` (see the printed command at the
# end), not a bare `kill` - the binary only traps SIGINT (ctrl-c), not
# SIGTERM, so launchd's own "stop" would otherwise just look like a crash
# and get respawned by KeepAlive.

set -euo pipefail

PORT="${1:-4919}"
ROOT_SOURCE="${2:-127.0.0.1:4939}"

CHASSIS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BINARY="$CHASSIS_DIR/target/release/bottom_up"
DATA_DIR="$CHASSIS_DIR/.data-$PORT"
LOG_FILE="$CHASSIS_DIR/.data-$PORT.log"
LABEL="com.brianebert.chassis-$PORT"
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"

if [ -e "$DATA_DIR" ]; then
  echo "error: $DATA_DIR already exists - refusing to overwrite a possibly-real DATA_DIR." >&2
  echo "Remove it yourself first if you really want a fresh instance at this port." >&2
  exit 1
fi

if [ -e "$PLIST" ]; then
  echo "error: $PLIST already exists - a launchd job for this port may already be installed." >&2
  exit 1
fi

if [ ! -x "$BINARY" ]; then
  echo "binary not found at $BINARY - building release binary..."
  (cd "$CHASSIS_DIR" && cargo build --release)
fi

ROOT_NAMESPACE_FILE="$CHASSIS_DIR/.data-4939/.iroh-root-namespace"
if [ ! -f "$ROOT_NAMESPACE_FILE" ]; then
  echo "error: $ROOT_NAMESPACE_FILE not found - can't determine the root namespace to join." >&2
  echo "Pass a different root-source sidecar, or run this from a machine with one already joined." >&2
  exit 1
fi
ROOT_NAMESPACE="$(cat "$ROOT_NAMESPACE_FILE")"

echo "fetching a live root ticket for $ROOT_NAMESPACE from $ROOT_SOURCE..."
TICKET_JSON="$(curl -sf "http://$ROOT_SOURCE/documents/$ROOT_NAMESPACE/ticket")"
ROOT_TICKET="$(echo "$TICKET_JSON" | python3 -c '
import json, sys
d = json.load(sys.stdin)
ticket = d.get("write_ticket") or d.get("read_ticket")
if not ticket:
    sys.exit("no ticket in response: " + json.dumps(d))
print(ticket)
')"
echo "got a $([ "$(echo "$TICKET_JSON" | python3 -c 'import json,sys; print("write" if json.load(sys.stdin).get("write_ticket") else "read")')" = write ] && echo write || echo read) ticket."

mkdir -p "$HOME/Library/LaunchAgents"
cat > "$PLIST" <<PLIST_EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>$LABEL</string>
    <key>ProgramArguments</key>
    <array>
        <string>$BINARY</string>
    </array>
    <key>WorkingDirectory</key>
    <string>$CHASSIS_DIR</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>DATA_DIR</key>
        <string>$DATA_DIR</string>
        <key>BOTTOM_UP_LISTEN</key>
        <string>127.0.0.1:$PORT</string>
        <key>BOTTOM_UP_ROOT_TICKET</key>
        <string>$ROOT_TICKET</string>
    </dict>
    <key>RunAtLoad</key>
    <false/>
    <key>KeepAlive</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>StandardOutPath</key>
    <string>$LOG_FILE</string>
    <key>StandardErrorPath</key>
    <string>$LOG_FILE</string>
</dict>
</plist>
PLIST_EOF

echo "wrote $PLIST"

UID_NUM="$(id -u)"
launchctl bootstrap "gui/$UID_NUM" "$PLIST"
launchctl kickstart "gui/$UID_NUM/$LABEL"

echo
echo "started: $LABEL on port $PORT (DATA_DIR=$DATA_DIR, log=$LOG_FILE)"
echo "check status:  launchctl print gui/$UID_NUM/$LABEL"
echo "stop for real: launchctl bootout gui/$UID_NUM/$LABEL"
echo "restart it:    launchctl kickstart -k gui/$UID_NUM/$LABEL"
