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
# Usage: ./install-chassis.sh [port]
#   port - defaults to 4919 (unused locally; matches the gateway's own
#          internal port for consistency - no actual conflict since this
#          runs on a different machine).
#
#   ./install-chassis.sh --check-update
#     Compares a combined hash of the installed binary AND the installer
#     script against the latest published release's (a few bytes, not a
#     full download) and reports whether an update is available. Covers
#     a script-only release, not just a binary change. Makes no changes
#     either way.
#
#   ./install-chassis.sh --update
#     Downloads the latest release, and - only if that combined hash
#     actually differs from what's installed - stops every local chassis
#     sidecar launchd job (engineering.chassis.sidecar-*, whatever port(s)
#     this Mac is running), replaces the one shared binary they all run
#     AND the persisted installer script
#     (~/Library/Application Support/chassis/{bin/bottom_up,install-chassis.sh}),
#     and restarts each job. DATA_DIR and the root ticket are untouched;
#     the only plist change is adding any missing PLIST_ENV_DEFAULTS
#     entry (never overwriting an existing one). When already up to date,
#     it still adds missing entries and restarts just those jobs - a
#     release that introduces a new entry needs a second --update on
#     existing installs, since the first runs the old script's logic.
#     Requires an existing install
#     (run the installer normally first).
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

# Both overridable for testing against a scratch install dir / a local
# fake release server instead of the real ones - unset, these are exactly
# the real packaged-install location and the real public release.
UPDATE_INSTALL_DIR="${CHASSIS_INSTALL_DIR:-$HOME/Library/Application Support/chassis}"
UPDATE_BINARY="$UPDATE_INSTALL_DIR/bin/bottom_up"
# The installer script itself, persisted here at install time (see the
# standalone-mode branch below) specifically so there's a stable local
# file to re-hash on a later --check-update/--update - the script you
# actually ran may have come from ~/Downloads or /tmp and be long gone by
# then. Hashing the binary alone missed script-only releases (e.g. this
# very feature's first release changed no Rust source, so the binary was
# byte-identical to the prior build).
UPDATE_SCRIPT="$UPDATE_INSTALL_DIR/install-chassis.sh"
RELEASE_LATEST_BASE="${CHASSIS_RELEASE_BASE:-https://github.com/brianebert/chassis-releases/releases/latest/download}"

# Combined script+binary hash, fixed order (script then binary) - matches
# build.sh's chassis.sha256 exactly. If no persisted script copy exists
# yet (an install from before this feature shipped), hashes the binary
# alone instead of erroring - that value can never coincidentally match a
# real chassis.sha256, so it correctly always signals "update available"
# until the first --update creates the persisted copy.
local_combined_hash() {
  if [ -f "$UPDATE_SCRIPT" ]; then
    cat "$UPDATE_SCRIPT" "$UPDATE_BINARY" | shasum -a 256 | awk '{print $1}'
  else
    shasum -a 256 "$UPDATE_BINARY" | awk '{print $1}'
  fi
}

check_for_update() {
  if [ ! -x "$UPDATE_BINARY" ]; then
    echo "error: no existing install found at $UPDATE_BINARY - run the installer normally first." >&2
    exit 1
  fi
  local_hash="$(local_combined_hash)"
  remote_hash="$(curl -fsSL "$RELEASE_LATEST_BASE/chassis.sha256" 2>/dev/null | awk '{print $1}')"
  if [ -z "$remote_hash" ]; then
    echo "error: could not fetch latest release hash from $RELEASE_LATEST_BASE/chassis.sha256" >&2
    exit 2
  fi
  if [ "$local_hash" = "$remote_hash" ]; then
    echo "chassis is up to date (sha256 $local_hash)."
    exit 0
  fi
  echo "update available:"
  echo "  installed: $local_hash"
  echo "  latest:    $remote_hash"
  if [ ! -f "$UPDATE_SCRIPT" ]; then
    echo "  (no persisted installer script found locally - will be saved by --update)"
  fi
  echo "run '$0 --update' to install it."
  exit 3
}

# Environment entries added to the launchd job after a sidecar may already
# have been installed. --update only swaps the binary and script, never
# rewrites the plist, so without this an existing install would never pick
# up a new entry. Idempotent: adds only what's missing, never overwrites a
# value already there (including one the user changed by hand). Prints the
# plist path if it changed anything.
PLIST_ENV_DEFAULTS=(
  # Pause sync across lid-close/sleep (see spawn_sleep_aware_sync_guard in
  # src/main.rs). Without it, a sleep/wake can leave the sidecar stuck at
  # zero gossip neighbors until restarted - hit live on 4919 2026-10-24.
  "BOTTOM_UP_SLEEP_AWARE_SYNC=1"
  # Serve each app on its own http://<app>.localhost:<port> origin, and
  # enable the chassis wallet at http://wallet.localhost:<port>/ (see
  # "Per-app browser origins" in src/main.rs). Local installs only.
  "BOTTOM_UP_APP_ORIGINS=1"
)

ensure_plist_env() {
  local plist="$1" entry key value changed=""
  for entry in "${PLIST_ENV_DEFAULTS[@]}"; do
    key="${entry%%=*}"
    value="${entry#*=}"
    if ! /usr/libexec/PlistBuddy -c "Print :EnvironmentVariables:$key" "$plist" >/dev/null 2>&1; then
      /usr/libexec/PlistBuddy -c "Add :EnvironmentVariables:$key string $value" "$plist"
      echo "  added $key=$value to $(basename "$plist")" >&2
      changed=1
    fi
  done
  if [ -n "$changed" ]; then
    echo "$plist"
  fi
}

do_update() {
  if [ ! -x "$UPDATE_BINARY" ]; then
    echo "error: no existing install found at $UPDATE_BINARY - run the installer normally first." >&2
    exit 1
  fi

  echo "fetching latest chassis-macos.tar.gz..."
  TMP_DIR="$(mktemp -d)"
  trap 'rm -rf "$TMP_DIR"' EXIT
  curl -fsSL "$RELEASE_LATEST_BASE/chassis-macos.tar.gz" -o "$TMP_DIR/chassis-macos.tar.gz"
  tar -xzf "$TMP_DIR/chassis-macos.tar.gz" -C "$TMP_DIR"
  NEW_BINARY="$TMP_DIR/chassis-macos/bottom_up"
  NEW_SCRIPT="$TMP_DIR/chassis-macos/install-chassis.sh"
  if [ ! -x "$NEW_BINARY" ]; then
    echo "error: downloaded tarball is missing bottom_up" >&2
    exit 1
  fi
  if [ ! -f "$NEW_SCRIPT" ]; then
    echo "error: downloaded tarball is missing install-chassis.sh" >&2
    exit 1
  fi

  NEW_HASH="$(cat "$NEW_SCRIPT" "$NEW_BINARY" | shasum -a 256 | awk '{print $1}')"
  OLD_HASH="$(local_combined_hash)"

  UID_NUM="$(id -u)"
  shopt -s nullglob 2>/dev/null || true
  PLISTS=("$HOME/Library/LaunchAgents"/engineering.chassis.sidecar-*.plist)

  if [ "$NEW_HASH" = "$OLD_HASH" ]; then
    # Still apply missing plist env entries: the first --update onto a
    # release that introduces one runs the *previous* release's
    # do_update, which doesn't know about it - so a second --update (now
    # running this script) is what actually patches the plist.
    local plist label patched=0
    for plist in "${PLISTS[@]}"; do
      if [ -n "$(ensure_plist_env "$plist")" ]; then
        label="$(basename "$plist" .plist)"
        echo "  restarting $label to apply its new environment"
        launchctl bootout "gui/$UID_NUM/$label" 2>/dev/null || true
        launchctl bootstrap "gui/$UID_NUM" "$plist" 2>/dev/null || true
        launchctl kickstart "gui/$UID_NUM/$label"
        patched=$((patched + 1))
      fi
    done
    echo "already up to date (sha256 $NEW_HASH)$([ "$patched" -gt 0 ] && echo " - updated environment of $patched job(s)" || echo " - nothing to do")."
    exit 0
  fi

  if [ ${#PLISTS[@]} -eq 0 ]; then
    echo "error: no engineering.chassis.sidecar-* launchd jobs found - nothing to restart." >&2
    exit 1
  fi

  echo "stopping ${#PLISTS[@]} local chassis job(s)..."
  for plist in "${PLISTS[@]}"; do
    LABEL="$(basename "$plist" .plist)"
    echo "  bootout $LABEL"
    launchctl bootout "gui/$UID_NUM/$LABEL" 2>/dev/null || true
  done

  echo "installing new binary and installer script ($OLD_HASH -> $NEW_HASH)..."
  cp "$NEW_BINARY" "$UPDATE_BINARY"
  chmod +x "$UPDATE_BINARY"
  cp "$NEW_SCRIPT" "$UPDATE_SCRIPT"
  chmod +x "$UPDATE_SCRIPT"
  # Same reasoning as the first-install copy below: a curl'd file is never
  # quarantined, so this is normally a no-op - kept for the same edge case
  # (this script itself reached this Mac via a quarantined path).
  xattr -d com.apple.quarantine "$UPDATE_BINARY" 2>/dev/null || true
  xattr -d com.apple.quarantine "$UPDATE_SCRIPT" 2>/dev/null || true

  echo "restarting ${#PLISTS[@]} local chassis job(s)..."
  for plist in "${PLISTS[@]}"; do
    ensure_plist_env "$plist" >/dev/null
    LABEL="$(basename "$plist" .plist)"
    echo "  bootstrap+kickstart $LABEL"
    launchctl bootstrap "gui/$UID_NUM" "$plist" 2>/dev/null || true
    launchctl kickstart "gui/$UID_NUM/$LABEL"
  done
  echo "update complete."
}

case "${1:-}" in
  --check-update)
    check_for_update
    ;;
  --update)
    do_update
    exit 0
    ;;
esac

echo "This joins your Mac to the shared chassis.engineering/nobody.news network"
echo "with write access to its shared app registry (same access every sidecar in"
echo "that network already has - see this script's own header comment)."
echo

PORT="${1:-4919}"

# Fetched live from the gateway chassis on 2026-10-20. The namespace half
# never changes short of a full root-document rotation (same rare event
# class as tss's own 2026-09-08 rotation); the nodes half can go stale if
# the gateway's own network setup ever changes, though gossip/presence-based
# rediscovery has been observed routing around stale entries once any one
# contact succeeds. Refresh it from the gateway chassis's root-document
# ticket if this ever stops working.
ROOT_NAMESPACE="28f7400ea6105f5cb1dc0e3d61709e546d8a7bb7565c239edab9f01fb595eeeb"
ROOT_TICKET="appaaaaaic25razkmn7j5j5s37fgottehwjefjpfgk5xjkfc6ngkha45sux4aa4wvqq4zkussyhpsbxmsnhwq6lupmjnhc7vurt35ttqlims4j7qiyhaazgq5duobztulzpmvzhm4rxgz2ha3thnvzhgnlfoj4c45lto4ys44tfnrqxsltjojxwqlltozrs4y3pnuxqcaakbifadp6qaiaqacroaac37uacaeaau6aaak75aaqbachw5qc5x7iaeaiavqn6aan72abacafmdpuadp6qai"

# Without this, a brand-new node can never actually reach the fleet at all:
# every existing sidecar binds exclusively through an authenticated relay
# (ervr76tpngmrs5erx.usw1.relay.iroh-svc.com), which deterministically
# denies any connection attempt from a client that can't present a valid
# token derived from this exact key - confirmed live 2026-10-22 (see
# project memory on the installer sync investigation). This is the same
# real, currently-shared secret every existing sidecar already uses - a
# deliberate choice, not an oversight: it means anyone who runs this
# installer can extract this key from their own disk and reuse it
# elsewhere (consuming this project's iroh-services account quota, or
# presenting as "authenticated" on that relay indefinitely - there is no
# cheap per-installer revocation, unlike the root ticket above, which can
# be rotated independently). Chosen anyway for the telemetry a real
# install base is worth, with eyes open about the tradeoff. If this is
# ever leaked/abused badly enough to need addressing, rotating it means
# replacing iroh_api_key.txt on every existing sidecar too, not just
# future installs.
IROH_API_KEY="servicesaaqby5kzpnybxsriax4zrue7iva2ctcinxg4kxuepnhrzhoj3sbe42wz2ipoyxclwu5kkefp4b2ruhxq23e52yj6voszo6bthtttupt2weaa"

# Enables this sidecar's own /create-app (app-building chat UI): with no
# direct Anthropic/Tenki key of its own, it signs its requests and routes
# them through the gateway chassis's /tenki-proxy, the same way the three
# local fleet sidecars (4939/4949/4950) already do. The gateway's own
# whitelist (hand-maintained, tenki_proxy_whitelist.txt) must separately
# list this sidecar's endpoint id - printed at startup as "document host
# endpoint id: ..." - before /create-app actually works; setting this
# alone is necessary but not sufficient.
TENKI_PROXY_URL="https://nobody.news/apps/tenki-proxy"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# Two ways this script gets run:
#  - from inside a full chassis git checkout (Cargo.toml next to it) - dev
#    mode, use/build target/release/bottom_up in place, same as always.
#  - standalone, downloaded+extracted with a prebuilt binary sitting right
#    next to this script (no Cargo.toml, no target/) - copy
#    that binary once into a permanent per-user location so the running
#    service doesn't depend on wherever this was unpacked (e.g. ~/Downloads)
#    still existing later.
if [ -f "$SCRIPT_DIR/Cargo.toml" ]; then
  CHASSIS_DIR="$SCRIPT_DIR"
  BINARY="$CHASSIS_DIR/target/release/bottom_up"
  if [ ! -x "$BINARY" ]; then
    echo "binary not found at $BINARY - building release binary..."
    (cd "$CHASSIS_DIR" && cargo build --release)
  fi
  DATA_DIR="$CHASSIS_DIR/.data-$PORT"
  LOG_FILE="$CHASSIS_DIR/.data-$PORT.log"
else
  INSTALL_DIR="$HOME/Library/Application Support/chassis"
  BINARY="$INSTALL_DIR/bin/bottom_up"
  # Persist a copy of this script itself too, every run, not just on
  # first install - purely so --check-update/--update have a stable local
  # file to re-hash later (see UPDATE_SCRIPT above); the copy you actually
  # ran may have come from ~/Downloads or /tmp and be gone by then. Skip
  # if you're running the persisted copy itself (e.g. installing a second
  # port from it after deleting the original download) - cp onto itself
  # would otherwise abort the whole script.
  mkdir -p "$INSTALL_DIR"
  if [ "$SCRIPT_DIR/install-chassis.sh" != "$INSTALL_DIR/install-chassis.sh" ]; then
    cp "$SCRIPT_DIR/install-chassis.sh" "$INSTALL_DIR/install-chassis.sh"
    chmod +x "$INSTALL_DIR/install-chassis.sh"
  fi
  if [ ! -x "$BINARY" ]; then
    if [ ! -x "$SCRIPT_DIR/bottom_up" ]; then
      echo "error: no bundled bottom_up binary next to this script, and none already installed at $BINARY." >&2
      exit 1
    fi
    echo "installing bottom_up to $BINARY..."
    mkdir -p "$INSTALL_DIR/bin"
    cp "$SCRIPT_DIR/bottom_up" "$BINARY"
    chmod +x "$BINARY"
    # A file curl writes to disk never gets the com.apple.quarantine xattr
    # that a browser/Mail/AirDrop download would (that flag, not the
    # binary's missing code signature by itself, is what makes Gatekeeper
    # show its "cannot be opened" dialog) - so this is normally a no-op.
    # Still worth clearing explicitly in case this copy of the script was
    # itself downloaded through a browser and carried the attribute onto
    # this binary by sitting next to it in the same quarantined archive.
    xattr -d com.apple.quarantine "$BINARY" 2>/dev/null || true
  fi
  CHASSIS_DIR="$INSTALL_DIR"
  DATA_DIR="$INSTALL_DIR/data-$PORT"
  LOG_FILE="$INSTALL_DIR/data-$PORT.log"
fi

LABEL="engineering.chassis.sidecar-$PORT"
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"

if [ -e "$DATA_DIR" ]; then
  echo "error: $DATA_DIR already exists - refusing to overwrite a possibly-real DATA_DIR." >&2
  echo "Remove it yourself first if you really want a fresh instance at this port." >&2
  echo "Looking to update an existing install instead? Run: $0 --check-update" >&2
  exit 1
fi

if [ -e "$PLIST" ]; then
  echo "error: $PLIST already exists - a launchd job for this port may already be installed." >&2
  echo "Looking to update it instead? Run: $0 --check-update" >&2
  exit 1
fi

# Must land in DATA_DIR itself (read_iroh_services_key in src/main.rs reads
# <DATA_DIR>/iroh_api_key.txt) and before the binary's first start, since
# bind_endpoint_with_services only checks for this file once, at bind time.
mkdir -p "$DATA_DIR"
echo "$IROH_API_KEY" > "$DATA_DIR/iroh_api_key.txt"
chmod 600 "$DATA_DIR/iroh_api_key.txt"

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
        <key>BOTTOM_UP_TENKI_PROXY_URL</key>
        <string>$TENKI_PROXY_URL</string>
        <key>BOTTOM_UP_SLEEP_AWARE_SYNC</key>
        <string>1</string>
        <key>BOTTOM_UP_APP_ORIGINS</key>
        <string>1</string>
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
