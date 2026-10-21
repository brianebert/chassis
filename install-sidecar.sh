#!/usr/bin/env bash
# Installs a new, launchd-supervised chassis sidecar, joined to the shared
# fleet's root document - works on any machine, not just one already
# sitting next to another sidecar: the namespace and a write ticket for it
# are both baked in below as constants, sourced from the gateway chassis
# (nobody.news/chassis.engineering), which is the one fleet member with
# genuinely public, relay-based (VPN-independent - confirmed live
# 2026-09-25) endpoint addresses. No other sidecar is reachable from
# outside its own host at all (all bound to 127.0.0.1), so this is the only
# ticket source that actually works for an installer handed to someone
# else's machine.
#
# This grants full root-document WRITE access to anyone who runs this
# script - every existing sidecar already holds the same write access (it
# is not origin-restricted the way tss/chat are), so this just extends that
# same model to wherever this installer goes. Revisit if that's ever not
# the intended policy (e.g. a read-only default, with write granted
# separately) - deliberately kept simple for now.
#
# Usage: ./install-sidecar.sh [port]
#   port - defaults to 4919 (unused locally; matches the gateway's own
#          internal port for consistency - no actual conflict since this
#          runs on a different machine).
#
# BOTTOM_UP_ROOT_TICKET's required shape, for reference (confirmed against
# iroh-docs' own DocTicket/Capability types): a `capability` - Read(id), no
# secret needed, or Write(secret), the actual 32-byte key, not derivable
# from the namespace id alone - plus `nodes`, the endpoint addresses to
# dial first. The constant below bundles both; the namespace id portion of
# it is also independently stable/public (NamespaceId), safe to read out of
# this script if useful for anything else.
#
# What this does NOT do: start at login/boot (RunAtLoad is false - you
# start it yourself), or require any manual re-import afterward
# (BOTTOM_UP_ROOT_TICKET is baked permanently into the launchd job's
# environment - re-importing an already-known namespace on every restart is
# idempotent and cheap, see join_root_document in src/main.rs).
#
# Stopping it for real: `launchctl bootout` (see the printed command at the
# end), not a bare `kill` - the binary only traps SIGINT (ctrl-c), not
# SIGTERM, so launchd's own "stop" would otherwise just look like a crash
# and get respawned by KeepAlive.

set -euo pipefail

PORT="${1:-4919}"

# Fetched live from the gateway chassis on 2026-10-20. The namespace half never changes short of a
# full root-document rotation (same rare event class as tss's own
# 2026-09-08 rotation); the nodes half can go stale if the gateway's own
# network setup ever changes, though gossip/presence-based rediscovery has
# been observed routing around stale entries once any one contact
# succeeds. Refresh by re-running the same curl against the gateway if this
# ever stops working.
ROOT_NAMESPACE="28f7400ea6105f5cb1dc0e3d61709e546d8a7bb7565c239edab9f01fb595eeeb"
ROOT_TICKET="appaaaaaic25razkmn7j5j5s37fgottehwjefjpfgk5xjkfc6ngkha45sux4aa4wvqq4zkussyhpsbxmsnhwq6lupmjnhc7vurt35ttqlims4j7qiyhaazgq5duobztulzpmvzhm4rxgz2ha3thnvzhgnlfoj4c45lto4ys44tfnrqxsltjojxwqlltozrs4y3pnuxqcaakbifadp6qaiaqacroaac37uacaeaau6aaak75aaqbachw5qc5x7iaeaiavqn6aan72abacafmdpuadp6qai"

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
