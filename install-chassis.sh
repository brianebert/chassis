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
# Usage: ./install-chassis.sh [--headless] [--testnet | --mainnet]
#          [--data-dir DIR] [--env KEY=VALUE]... [port]
#   port - defaults to 4919 (unused locally; matches the gateway's own
#          internal port for consistency - no actual conflict since this
#          runs on a different machine).
#
#   --headless
#     For a Mac that runs chassis with nobody logged in (a Mac mini server,
#     installed over ssh). Installs a system launchd job
#     (/Library/LaunchDaemons, run as your user; asks for sudo) instead of
#     a per-login agent, so it starts at boot and survives logout. A login
#     agent can't be loaded over ssh with nobody at the screen at all
#     ("Bootstrap failed: 125: Domain does not support specified action").
#     Differences from a normal install:
#     - It waits, at every start, for the binary and DATA_DIR to exist, so
#       an install on an external volume (a symlinked
#       ~/Library/Application Support/chassis) starts once the volume is
#       mounted instead of failing until then.
#     - It keeps the Mac from idle-sleeping while chassis runs
#       (caffeinate -i, released when chassis exits): asleep, a server is off
#       the network. BOTTOM_UP_KEEP_AWAKE=0 in DATA_DIR/chassis.conf opts
#       out. The display can still sleep.
#     - The wallet keeps its sealing key in a file in DATA_DIR
#       (BOTTOM_UP_WALLET_KEY_STORE=file): the login Keychain is locked
#       with nobody logged in.
#     - Voice is off (BOTTOM_UP_VOICE=0): no microphone, speaker or browser.
#     Run it as your own user, not with sudo. If this port already has a
#     normal install (e.g. one whose bootstrap failed over ssh), it is
#     switched over: the login agent is removed and its DATA_DIR kept.
#     For unattended recovery after a power cut, also consider
#     `sudo pmset -a autorestart 1`; external volumes mount without a login
#     only with `sudo defaults write
#     /Library/Preferences/SystemConfiguration/autodiskmount
#     AutomountDisksWithoutUserLogin -bool true` (unencrypted volumes).
#
#   --testnet | --mainnet
#     The money network for the wallet, payments and swaps: Stellar and
#     bitcoin test networks (fake money), or mainnet (real money). Without
#     either, the installer asks when it can (a terminal is attached) and
#     otherwise uses testnet, as the .pkg does. Written to the job as
#     BOTTOM_UP_STELLAR_NETWORK; bitcoin follows it. Updates never change
#     it. To switch later, change BOTTOM_UP_STELLAR_NETWORK in the job's
#     plist and restart the job; swaps started on the other network pause
#     until you switch back.
#
#   --data-dir DIR
#     Run the job on an existing data directory instead of making a new
#     one: for moving a chassis that was started by hand onto the
#     installed binary, keeping its identity (.iroh-endpoint.key), its
#     documents and their write tickets. DIR must hold .iroh-endpoint.key
#     and no other chassis job may name it. The log goes next to it, as
#     DIR.log. Stop the hand-run chassis first: the port must be free.
#
#   --env KEY=VALUE
#     An extra BOTTOM_UP_* setting for the job, repeatable, e.g.
#     --env BOTTOM_UP_BITCOIN_NETWORK=testnet4. It overrides the
#     installer's own value for that key (not DATA_DIR or
#     BOTTOM_UP_LISTEN, which --data-dir and the port set). Setting
#     BOTTOM_UP_BITCOIN_RPC_URL drops the default BOTTOM_UP_BITCOIN_RPC_PEER,
#     since chassis refuses both.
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
# end), not a bare `kill` - KeepAlive respawns the job however it exits.
# (SIGINT and SIGTERM both shut chassis down cleanly, committing pending
# blob writes first.)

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
# Where --headless installs its system job; overridable for testing.
DAEMON_DIR="${CHASSIS_LAUNCHD_DAEMON_DIR:-/Library/LaunchDaemons}"
# The Apple Developer team that signs release binaries (v8 on); must match
# TEAM_ID in release/build.sh. --update refuses a binary this team didn't
# sign: chassis.sha256 comes from the same release as the binary, so it
# catches a corrupt download but not a tampered release.
RELEASE_TEAM_ID="8LZB8WN288"

# launchd domain, and the command prefix, for a job's plist: a headless
# (system) job is root's to load and edit, a normal one is the login
# session's.
plist_domain() {
  case "$1" in
    "$DAEMON_DIR"/*) echo "system" ;;
    *) echo "gui/$(id -u)" ;;
  esac
}
as_owner() {
  local plist="$1"
  shift
  case "$plist" in
    "$DAEMON_DIR"/*) sudo "$@" ;;
    *) "$@" ;;
  esac
}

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
# The chassis on the project's Mac mini that serves bitcoind (mainnet and
# testnet4) over iroh, so a new chassis's bitcoin wallet and swaps work
# without a bitcoind of its own. When it isn't answering, the wallet falls
# back to the network's public Esplora server (swaps wait for it). Set
# BOTTOM_UP_BITCOIN_RPC_PEER (or BOTTOM_UP_BITCOIN_RPC_URL instead) in the
# job to use another bitcoind.
BITCOIN_RPC_PEER="dd676b1df19f6e05c9f1a85cdaef687190baf55ccb765e03092f477cc378289f"

PLIST_ENV_DEFAULTS=(
  # Pause sync across lid-close/sleep (see spawn_sleep_aware_sync_guard in
  # src/main.rs). Without it, a sleep/wake can leave the sidecar stuck at
  # zero gossip neighbors until restarted - hit live on 4919 2026-10-24.
  "BOTTOM_UP_SLEEP_AWARE_SYNC=1"
  # Serve each app on its own http://<app>.localhost:<port> origin, and
  # enable the chassis wallet at http://wallet.localhost:<port>/ (see
  # "Per-app browser origins" in src/main.rs). Local installs only.
  "BOTTOM_UP_APP_ORIGINS=1"
  # bitcoind over iroh from the project's Mac mini (see BITCOIN_RPC_PEER).
  "BOTTOM_UP_BITCOIN_RPC_PEER=$BITCOIN_RPC_PEER"
)

ensure_plist_env() {
  local plist="$1" entry key value changed=""
  for entry in "${PLIST_ENV_DEFAULTS[@]}"; do
    key="${entry%%=*}"
    value="${entry#*=}"
    # A job with its own bitcoind keeps it: chassis refuses both settings.
    if [ "$key" = BOTTOM_UP_BITCOIN_RPC_PEER ] &&
      /usr/libexec/PlistBuddy -c "Print :EnvironmentVariables:BOTTOM_UP_BITCOIN_RPC_URL" "$plist" >/dev/null 2>&1; then
      continue
    fi
    if ! /usr/libexec/PlistBuddy -c "Print :EnvironmentVariables:$key" "$plist" >/dev/null 2>&1; then
      as_owner "$plist" /usr/libexec/PlistBuddy -c "Add :EnvironmentVariables:$key string $value" "$plist"
      echo "  added $key=$value to $(basename "$plist")" >&2
      changed=1
    fi
  done
  # A job still joined to a replaced public root moves to the current one
  # (PUBLISHING-DESIGN.md, "Moving to the new root"). Only an exact old
  # public ticket is swapped: a job pointed at any other root keeps it.
  local current_root replaced
  current_root="$(/usr/libexec/PlistBuddy -c "Print :EnvironmentVariables:BOTTOM_UP_ROOT_TICKET" "$plist" 2>/dev/null || true)"
  for replaced in "${REPLACED_ROOT_TICKETS[@]+"${REPLACED_ROOT_TICKETS[@]}"}"; do
    if [ -n "$current_root" ] && [ "$current_root" = "$replaced" ]; then
      as_owner "$plist" /usr/libexec/PlistBuddy -c "Set :EnvironmentVariables:BOTTOM_UP_ROOT_TICKET $ROOT_TICKET" "$plist"
      echo "  moved $(basename "$plist") to the current root document" >&2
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
  install_release_files "$TMP_DIR/chassis-macos/bottom_up" "$TMP_DIR/chassis-macos/install-chassis.sh"
}

# Whether a job's ProgramArguments name the installed binary: the agent
# runs it directly, a --headless daemon passes it to its launcher.
runs_installed_binary() {
  local i=0 arg
  while arg="$(/usr/libexec/PlistBuddy -c "Print :ProgramArguments:$i" "$1" 2>/dev/null)"; do
    [ "$arg" = "$UPDATE_BINARY" ] && return 0
    i=$((i + 1))
  done
  return 1
}

# Every chassis launchd job on this Mac that runs the installed binary:
# normal (login agent) and --headless (system daemon) alike. A job running
# some other build, such as a developer's checkout, goes in OTHER_PLISTS
# and is never stopped or restarted by an update.
chassis_plists() {
  local plist
  shopt -s nullglob 2>/dev/null || true
  PLISTS=()
  OTHER_PLISTS=()
  for plist in "$HOME/Library/LaunchAgents"/engineering.chassis.sidecar-*.plist "$DAEMON_DIR"/engineering.chassis.sidecar-*.plist; do
    if runs_installed_binary "$plist"; then
      PLISTS+=("$plist")
    else
      OTHER_PLISTS+=("$plist")
    fi
  done
}

# Names the jobs an update leaves alone, and why.
report_other_plists() {
  local plist
  for plist in "${OTHER_PLISTS[@]+"${OTHER_PLISTS[@]}"}"; do
    echo "  leaving $(basename "$plist" .plist) alone: it doesn't run $UPDATE_BINARY"
  done
}

# Copies a file into place by rename, so a running chassis keeps its open
# copy and nothing ever sees a half-written binary.
replace_file() {
  cp "$1" "$2.new"
  chmod +x "$2.new"
  mv -f "$2.new" "$2"
}

# launchctl bootout returns before launchd has finished unloading the job.
# Loading it again before then fails, and a kickstart lands on the job on
# its way out, so the job ends up not loaded at all: seen on a v10 -> v11
# .pkg update, where all three jobs stopped and none came back while the
# log said "update complete".
stop_job() {
  local plist="$1" label domain i
  label="$(basename "$plist" .plist)"
  domain="$(plist_domain "$plist")"
  as_owner "$plist" launchctl bootout "$domain/$label" 2>/dev/null || true
  for i in $(seq 1 60); do
    as_owner "$plist" launchctl print "$domain/$label" >/dev/null 2>&1 || return 0
    sleep 0.5
  done
  echo "  warning: $label still hadn't unloaded after 30 s" >&2
}

# Loads and starts a job, and checks that it is loaded; retries for a
# while (see stop_job). Returns non-zero, and says so, if it never loads.
start_job() {
  local plist="$1" label domain i
  label="$(basename "$plist" .plist)"
  domain="$(plist_domain "$plist")"
  for i in $(seq 1 20); do
    as_owner "$plist" launchctl bootstrap "$domain" "$plist" 2>/dev/null || true
    if as_owner "$plist" launchctl print "$domain/$label" >/dev/null 2>&1; then
      as_owner "$plist" launchctl kickstart "$domain/$label" 2>/dev/null || true
      return 0
    fi
    sleep 1
  done
  echo "  error: $label didn't load; start it with: launchctl bootstrap $domain $plist" >&2
  return 1
}

# Fills in a job's plist settings by the installer script just installed,
# not this one: when --update runs, "this one" is the previous release's
# script, whose defaults (new settings, replaced root tickets) are a
# release behind. Falls back to this script's own if the new one can't.
apply_new_env() {
  if ! bash "$UPDATE_SCRIPT" --apply-env "$1" >/dev/null; then
    echo "  the new installer couldn't update $(basename "$1")'s settings; using this one's" >&2
    ensure_plist_env "$1" >/dev/null
  fi
}

# Installs a release's binary and installer script over the existing
# install and restarts every chassis job that runs it - or, when they're what's already
# installed, only fills in missing plist settings. --update passes the
# files it downloaded; --from-pkg the ones the .pkg put next to this
# script. Never touches any DATA_DIR.
#
# The .pkg's postinstall runs without a terminal, so it can't sudo: there
# a --headless (system) job gets the new binary on disk, and the log says
# how to restart it.
install_release_files() {
  local new_binary="$1" new_script="$2" plist label domain
  if [ ! -x "$new_binary" ]; then
    echo "error: release is missing bottom_up ($new_binary)" >&2
    exit 1
  fi
  if [ ! -f "$new_script" ]; then
    echo "error: release is missing install-chassis.sh ($new_script)" >&2
    exit 1
  fi
  if ! codesign --verify --strict \
    -R="anchor apple generic and certificate leaf[subject.OU] = \"$RELEASE_TEAM_ID\"" \
    "$new_binary" 2>/dev/null; then
    echo "error: this bottom_up is not signed by the chassis release team ($RELEASE_TEAM_ID); not installing it." >&2
    exit 1
  fi

  NEW_HASH="$(cat "$new_script" "$new_binary" | shasum -a 256 | awk '{print $1}')"
  OLD_HASH="$(local_combined_hash)"
  chassis_plists

  # Jobs this run can stop and start, and system jobs it can't (from the .pkg).
  local restart=() manual=()
  for plist in "${PLISTS[@]+"${PLISTS[@]}"}"; do
    if [ -n "$FROM_PKG" ] && [ "$(plist_domain "$plist")" = system ]; then
      manual+=("$plist")
    else
      restart+=("$plist")
    fi
  done

  if [ "$NEW_HASH" = "$OLD_HASH" ]; then
    # Still apply missing plist env entries: the first --update onto a
    # release that introduces one runs the *previous* release's
    # do_update, which doesn't know about it - so a second --update (now
    # running this script) is what actually patches the plist.
    local patched=0 failed=""
    for plist in "${restart[@]+"${restart[@]}"}"; do
      if [ -n "$(ensure_plist_env "$plist")" ]; then
        label="$(basename "$plist" .plist)"
        domain="$(plist_domain "$plist")"
        echo "  restarting $label to apply its new environment"
        stop_job "$plist"
        start_job "$plist" || failed=1
        patched=$((patched + 1))
      fi
    done
    echo "already up to date (sha256 $NEW_HASH)$([ "$patched" -gt 0 ] && echo " - updated environment of $patched job(s)" || echo " - nothing to do")."
    [ -z "$failed" ] || exit 1
    exit 0
  fi

  if [ ${#PLISTS[@]} -eq 0 ]; then
    echo "error: no engineering.chassis.sidecar-* launchd job runs $UPDATE_BINARY - nothing to restart." >&2
    exit 1
  fi

  report_other_plists
  echo "stopping ${#restart[@]} local chassis job(s)..."
  for plist in "${restart[@]+"${restart[@]}"}"; do
    echo "  bootout $(basename "$plist" .plist)"
    stop_job "$plist"
  done

  echo "installing new binary and installer script ($OLD_HASH -> $NEW_HASH)..."
  replace_file "$new_binary" "$UPDATE_BINARY"
  replace_file "$new_script" "$UPDATE_SCRIPT"
  # Same reasoning as the first-install copy below: a curl'd file is never
  # quarantined, so this is normally a no-op - kept for the same edge case
  # (this script itself reached this Mac via a quarantined path).
  xattr -d com.apple.quarantine "$UPDATE_BINARY" 2>/dev/null || true
  xattr -d com.apple.quarantine "$UPDATE_SCRIPT" 2>/dev/null || true

  echo "restarting ${#restart[@]} local chassis job(s)..."
  local failed=""
  for plist in "${restart[@]+"${restart[@]}"}"; do
    apply_new_env "$plist"
    echo "  bootstrap+kickstart $(basename "$plist" .plist)"
    start_job "$plist" || failed=1
  done
  for plist in "${manual[@]+"${manual[@]}"}"; do
    label="$(basename "$plist" .plist)"
    echo "  $label is a headless system job: the new binary is in place, restart it with"
    echo "    sudo launchctl kickstart -k system/$label"
  done
  if [ -n "$failed" ]; then
    echo "update installed, but some jobs didn't start again (above)." >&2
    exit 1
  fi
  echo "update complete."
}

# Fetched live from the gateway chassis on 2026-10-20. The namespace half
# never changes short of a full root-document rotation (same rare event
# class as tss's own 2026-09-08 rotation); the nodes half can go stale if
# the gateway's own network setup ever changes, though gossip/presence-based
# rediscovery has been observed routing around stale entries once any one
# contact succeeds. Refresh it from the gateway chassis's root-document
# ticket if this ever stops working.
ROOT_NAMESPACE="28f7400ea6105f5cb1dc0e3d61709e546d8a7bb7565c239edab9f01fb595eeeb"
ROOT_TICKET="appaaaaaic25razkmn7j5j5s37fgottehwjefjpfgk5xjkfc6ngkha45sux4aa4wvqq4zkussyhpsbxmsnhwq6lupmjnhc7vurt35ttqlims4j7qiyhaazgq5duobztulzpmvzhm4rxgz2ha3thnvzhgnlfoj4c45lto4ys44tfnrqxsltjojxwqlltozrs4y3pnuxqcaakbifadp6qaiaqacroaac37uacaeaau6aaak75aaqbachw5qc5x7iaeaiavqn6aan72abacafmdpuadp6qai"
# Public root tickets this release has replaced: --update swaps a job's
# BOTTOM_UP_ROOT_TICKET from any of these to ROOT_TICKET. Empty until the
# release that moves to the publishers-only root (PUBLISHING-DESIGN.md),
# which also lists the old namespace in src/presence.rs's ROOT_SUCCESSORS.
REPLACED_ROOT_TICKETS=()
# Defined above the option handling: --update and --from-pkg use both.

FROM_PKG=""
case "${1:-}" in
  --check-update)
    check_for_update
    ;;
  --update)
    do_update
    exit 0
    ;;
  --apply-env)
    # Internal: an --update (possibly an older release's) runs this on the
    # script it just installed, so the jobs get this release's settings.
    shift
    for plist in "$@"; do
      case "$(basename "$plist")" in
        engineering.chassis.sidecar-*.plist) [ -f "$plist" ] && ensure_plist_env "$plist" ;;
        *) echo "error: --apply-env takes chassis job plists, not $plist" >&2; exit 1 ;;
      esac
    done
    exit 0
    ;;
  --from-pkg)
    # Run by the .pkg's postinstall, from the folder it installed the new
    # files into. An existing install is updated in place from those files
    # (no download); otherwise this is a normal first install on the
    # default port.
    FROM_PKG=1
    chassis_plists
    if [ ${#PLISTS[@]} -gt 0 ]; then
      if [ ! -x "$UPDATE_BINARY" ]; then
        echo "error: found chassis jobs (${PLISTS[*]}) but no binary at $UPDATE_BINARY" >&2
        exit 1
      fi
      PKG_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
      install_release_files "$PKG_DIR/bottom_up" "$PKG_DIR/install-chassis.sh"
      exit 0
    fi
    shift
    ;;
esac

HEADLESS=""
PORT="4919"
NETWORK=""
GIVEN_DATA_DIR=""
EXTRA_ENV=()
while [ $# -gt 0 ]; do
  case "$1" in
    --headless) HEADLESS=1 ;;
    --testnet) NETWORK=testnet ;;
    --mainnet) NETWORK=mainnet ;;
    --data-dir)
      [ $# -ge 2 ] || { echo "error: --data-dir needs a directory" >&2; exit 1; }
      GIVEN_DATA_DIR="$2"; shift ;;
    --env)
      [ $# -ge 2 ] || { echo "error: --env needs KEY=VALUE" >&2; exit 1; }
      case "$2" in
        DATA_DIR=*|BOTTOM_UP_LISTEN=*)
          echo "error: --env can't set ${2%%=*}; use --data-dir or the port" >&2; exit 1 ;;
        BOTTOM_UP_*=*)
          if ! printf '%s' "${2%%=*}" | grep -qx 'BOTTOM_UP_[A-Z0-9_]*'; then
            echo "error: --env key must look like BOTTOM_UP_NAME, not ${2%%=*}" >&2; exit 1
          fi
          EXTRA_ENV+=("$2") ;;
        *) echo "error: --env takes BOTTOM_UP_KEY=VALUE, not $2" >&2; exit 1 ;;
      esac
      shift ;;
    -*) echo "error: unknown option $1" >&2; exit 1 ;;
    *)
      if ! printf '%s' "$1" | grep -qx '[0-9][0-9]*'; then
        echo "error: the port must be a number, not $1" >&2; exit 1
      fi
      PORT="$1" ;;
  esac
  shift
done
if [ -n "$HEADLESS" ] && [ "$(id -u)" = 0 ]; then
  echo "error: run --headless as your own user, not with sudo - it asks for sudo itself" >&2
  echo "where it needs it, and runs chassis as whoever ran this." >&2
  exit 1
fi

echo "This joins your Mac to the shared chassis.engineering/nobody.news network"
echo "with write access to its shared app registry (same access every sidecar in"
echo "that network already has - see this script's own header comment)."
echo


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
DAEMON_PLIST="$DAEMON_DIR/$LABEL.plist"

# --data-dir: an existing chassis data directory, used as is.
if [ -n "$GIVEN_DATA_DIR" ]; then
  if [ ! -d "$GIVEN_DATA_DIR" ] || [ ! -f "$GIVEN_DATA_DIR/.iroh-endpoint.key" ]; then
    echo "error: $GIVEN_DATA_DIR isn't a chassis data directory (no .iroh-endpoint.key)." >&2
    exit 1
  fi
  DATA_DIR="$(cd "$GIVEN_DATA_DIR" && pwd -P)"
  LOG_FILE="$DATA_DIR.log"
  shopt -s nullglob 2>/dev/null || true
  for other in "$HOME/Library/LaunchAgents"/engineering.chassis.sidecar-*.plist "$DAEMON_DIR"/engineering.chassis.sidecar-*.plist; do
    named="$(/usr/libexec/PlistBuddy -c "Print :EnvironmentVariables:DATA_DIR" "$other" 2>/dev/null || true)"
    if [ -n "$named" ] && [ -d "$named" ] && [ "$(cd "$named" && pwd -P)" = "$DATA_DIR" ]; then
      echo "error: $(basename "$other") already runs a chassis on $DATA_DIR." >&2
      exit 1
    fi
  done
fi

# --headless over an existing normal install of this same port (typically
# one whose bootstrap failed over ssh): switch it to a system job, keeping
# its DATA_DIR. Only when the agent's own plist names this exact DATA_DIR,
# so an unrelated DATA_DIR is never adopted.
ADOPT=""
if [ -n "$HEADLESS" ] && [ -e "$PLIST" ] && [ -e "$DATA_DIR" ] &&
  [ "$(/usr/libexec/PlistBuddy -c "Print :EnvironmentVariables:DATA_DIR" "$PLIST" 2>/dev/null)" = "$DATA_DIR" ]; then
  ADOPT=1
fi

if [ -e "$DAEMON_PLIST" ]; then
  echo "error: $DAEMON_PLIST already exists - a headless job for this port is already installed." >&2
  echo "Looking to update it instead? Run: $0 --check-update" >&2
  exit 1
fi

# Two chassis can't share a port, and a hand-run one still on it would
# keep running beside the new job.
if [ -z "$ADOPT" ] && lsof -nP -iTCP:"$PORT" -sTCP:LISTEN >/dev/null 2>&1; then
  echo "error: something is already listening on port $PORT." >&2
  echo "Moving a hand-run chassis? Stop it first (by its pid), then run this again." >&2
  exit 1
fi

if [ -e "$DATA_DIR" ] && [ -z "$ADOPT" ] && [ -z "$GIVEN_DATA_DIR" ]; then
  echo "error: $DATA_DIR already exists - refusing to overwrite a possibly-real DATA_DIR." >&2
  echo "Remove it yourself first if you really want a fresh instance at this port." >&2
  echo "Looking to update an existing install instead? Run: $0 --check-update" >&2
  exit 1
fi

if [ -e "$PLIST" ] && [ -z "$ADOPT" ]; then
  echo "error: $PLIST already exists - a launchd job for this port may already be installed." >&2
  echo "Looking to update it instead? Run: $0 --check-update" >&2
  exit 1
fi

# The money network, asked last so nothing above can still refuse the
# install after the question is answered. A login agent switched to
# headless keeps the network it had.
if [ -z "$NETWORK" ] && [ -n "$ADOPT" ]; then
  NETWORK="$(/usr/libexec/PlistBuddy -c "Print :EnvironmentVariables:BOTTOM_UP_STELLAR_NETWORK" "$PLIST" 2>/dev/null || true)"
fi
if [ -z "$NETWORK" ] && [ -z "$FROM_PKG" ] && { : </dev/tty; } 2>/dev/null; then
  echo "Which money network should this chassis's wallet, payments and swaps use?"
  echo "  testnet - Stellar testnet and bitcoin testnet4: free test money, for trying things out"
  echo "  mainnet - Stellar and bitcoin mainnet: real money"
  while [ -z "$NETWORK" ]; do
    printf "Network [testnet/mainnet] (testnet): "
    read -r answer </dev/tty || answer=""
    case "$answer" in
      ""|t|testnet) NETWORK=testnet ;;
      m|mainnet) NETWORK=mainnet ;;
      *) echo "  please answer testnet or mainnet" ;;
    esac
  done
fi
NETWORK="${NETWORK:-testnet}"
if [ "$NETWORK" = mainnet ]; then
  echo "mainnet: this chassis's wallet will hold real money. Keep only spending money in it;"
  echo "savings belong in a hardware or other hardened wallet."
else
  echo "testnet: test money only."
fi
echo

# Must land in DATA_DIR itself (read_iroh_services_key in src/main.rs reads
# <DATA_DIR>/iroh_api_key.txt) and before the binary's first start, since
# bind_endpoint_with_services only checks for this file once, at bind time.
if [ -z "$ADOPT" ] && { [ -z "$GIVEN_DATA_DIR" ] || [ ! -f "$DATA_DIR/iroh_api_key.txt" ]; }; then
  mkdir -p "$DATA_DIR"
  echo "$IROH_API_KEY" > "$DATA_DIR/iroh_api_key.txt"
  chmod 600 "$DATA_DIR/iroh_api_key.txt"
fi

# --env settings, written into a job plist before it's loaded.
apply_extra_env() {
  local entry key
  for entry in "${EXTRA_ENV[@]+"${EXTRA_ENV[@]}"}"; do
    key="${entry%%=*}"
    plutil -replace "EnvironmentVariables.$key" -string "${entry#*=}" "$1"
    if [ "$key" = BOTTOM_UP_BITCOIN_RPC_URL ]; then
      plutil -remove EnvironmentVariables.BOTTOM_UP_BITCOIN_RPC_PEER "$1" 2>/dev/null || true
    fi
    echo "  $key set"
  done
}

if [ -n "$HEADLESS" ]; then
  if [ -n "$ADOPT" ]; then
    echo "switching the existing install on port $PORT to a headless system job (keeping $DATA_DIR)"
    launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
    rm "$PLIST"
    echo "removed login agent $PLIST"
  fi
  # Messages from before chassis starts (the wait for its volume) go here,
  # on the startup disk: the real log may be on a volume not mounted yet.
  WAIT_LOG="$HOME/Library/Logs/$LABEL.log"
  mkdir -p "$HOME/Library/Logs"
  # macOS privacy protection (TCC) refuses a system job's writes to an
  # external volume with "Operation not permitted", and with nobody logged
  # in there is no prompt to approve. Seen on a Mac mini whose chassis
  # folder was a symlink into /Volumes: the launcher restarted every 10 s.
  ON_VOLUME=""
  for p in "$CHASSIS_DIR" "$DATA_DIR" "$(dirname "$LOG_FILE")" "$(dirname "$BINARY")"; do
    while [ ! -d "$p" ]; do p="$(dirname "$p")"; done
    real="$(cd "$p" && pwd -P)"
    case "$real" in /Volumes/*) ON_VOLUME="$p -> $real"; break ;; esac
  done
  # Started by launchd at every boot: wait for the binary and DATA_DIR (an
  # external volume may mount later), switch output to the real log, hold
  # an idle-sleep assertion for exactly as long as chassis runs (caffeinate
  # -w on this shell's pid, which `exec` hands to chassis), then become
  # chassis, so launchd's signals reach it directly.
  LAUNCHER='bin="$1"; data="$2"; log="$3"; dir="$4"; waited=0
while [ ! -x "$bin" ] || [ ! -d "$data" ]; do
  [ $((waited % 60)) -eq 0 ] && echo "$(date): waiting for $bin and $data (volume not mounted yet?)"
  waited=$((waited + 1)); sleep 5
done
cd "$dir" || exit 1
if ! ( : >>"$log" ) 2>/dev/null; then
  echo "$(date): cannot write $log - on an external volume? macOS blocks a system job from writing there; move the chassis folder to the startup disk or give bottom_up Full Disk Access"
  sleep 60; exit 1
fi
exec >>"$log" 2>&1
echo "$(date): starting chassis (headless)"
if ! grep -qsx "BOTTOM_UP_KEEP_AWAKE=0" "$data/chassis.conf"; then
  /usr/bin/caffeinate -i -w $$ &
fi
exec "$bin"'
  DAEMON_TMP="$(mktemp)"
  cat > "$DAEMON_TMP" <<PLIST_EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>$LABEL</string>
    <key>UserName</key>
    <string>$(id -un)</string>
    <key>GroupName</key>
    <string>$(id -gn)</string>
    <key>ProgramArguments</key>
    <array>
        <string>/bin/sh</string>
        <string>-c</string>
        <string>$(printf '%s' "$LAUNCHER" | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g')</string>
        <string>chassis-$PORT</string>
        <string>$BINARY</string>
        <string>$DATA_DIR</string>
        <string>$LOG_FILE</string>
        <string>$CHASSIS_DIR</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>HOME</key>
        <string>$HOME</string>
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
        <key>BOTTOM_UP_STELLAR_NETWORK</key>
        <string>$NETWORK</string>
        <key>BOTTOM_UP_BITCOIN_RPC_PEER</key>
        <string>$BITCOIN_RPC_PEER</string>
        <key>BOTTOM_UP_WALLET_KEY_STORE</key>
        <string>file</string>
        <key>BOTTOM_UP_VOICE</key>
        <string>0</string>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>StandardOutPath</key>
    <string>$WAIT_LOG</string>
    <key>StandardErrorPath</key>
    <string>$WAIT_LOG</string>
</dict>
</plist>
PLIST_EOF
  apply_extra_env "$DAEMON_TMP"
  plutil -lint -s "$DAEMON_TMP"
  echo "installing system job $DAEMON_PLIST (sudo may ask for your password)..."
  sudo install -m 644 -o root -g wheel "$DAEMON_TMP" "$DAEMON_PLIST"
  rm -f "$DAEMON_TMP"
  sudo launchctl bootstrap system "$DAEMON_PLIST"
  echo
  echo "started: $LABEL on port $PORT, headless, $NETWORK (DATA_DIR=$DATA_DIR, log=$LOG_FILE)"
  echo "startup and volume-wait messages: $WAIT_LOG"
  echo "check status:  sudo launchctl print system/$LABEL"
  echo "stop for real: sudo launchctl bootout system/$LABEL"
  echo "restart it:    sudo launchctl kickstart -k system/$LABEL"
  echo "optional:      sudo pmset -a autorestart 1   (start again after a power cut)"
  if [ -n "$ON_VOLUME" ]; then
    echo
    echo "WARNING: chassis files are on an external volume:"
    echo "    $ON_VOLUME"
    echo "macOS blocks a headless system job from writing to external volumes, so chassis"
    echo "will likely fail to start (\"Operation not permitted\" in $WAIT_LOG)."
    echo "Fix: keep the chassis folder on the startup disk (replace the symlink with a real"
    echo "folder), or grant Full Disk Access to $BINARY in System Settings >"
    echo "Privacy & Security; that grant may need repeating after each --update."
  fi
  exit 0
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
        <key>BOTTOM_UP_TENKI_PROXY_URL</key>
        <string>$TENKI_PROXY_URL</string>
        <key>BOTTOM_UP_SLEEP_AWARE_SYNC</key>
        <string>1</string>
        <key>BOTTOM_UP_APP_ORIGINS</key>
        <string>1</string>
        <key>BOTTOM_UP_STELLAR_NETWORK</key>
        <string>$NETWORK</string>
        <key>BOTTOM_UP_BITCOIN_RPC_PEER</key>
        <string>$BITCOIN_RPC_PEER</string>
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
apply_extra_env "$PLIST"

echo "wrote $PLIST"

UID_NUM="$(id -u)"
launchctl bootstrap "gui/$UID_NUM" "$PLIST"
launchctl kickstart "gui/$UID_NUM/$LABEL"

echo
echo "started: $LABEL on port $PORT, $NETWORK (DATA_DIR=$DATA_DIR, log=$LOG_FILE)"
echo "check status:  launchctl print gui/$UID_NUM/$LABEL"
echo "stop for real: launchctl bootout gui/$UID_NUM/$LABEL"
echo "restart it:    launchctl kickstart -k gui/$UID_NUM/$LABEL"
