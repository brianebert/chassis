#!/usr/bin/env bash
# Rebuilds the public install artifacts for a new chassis release:
#   - chassis-macos.tar.gz (arm64 binary + install-chassis.sh, for the
#     one-line `curl | tar | ./install-chassis.sh` terminal install)
#   - chassis.sha256 (what --check-update/--update compare against)
#
# The binary is signed with a Developer ID Application certificate
# (hardened runtime, fixed identifier, secure timestamp) and notarized by
# Apple before it is hashed or packaged. install-chassis.sh --update
# refuses a binary not signed by RELEASE_TEAM_ID, and the fixed
# identifier lets macOS keep a user's permissions (keychain, microphone,
# Full Disk Access) across updates. The double-click .pkg is not built
# until its in-place updater exists: release/distribution.xml and
# release/scripts are kept for that.
#
# Signing and notarizing need, on this Mac:
#   - the Developer ID Application identity, named by its SHA-1 in
#     CHASSIS_SIGN_IDENTITY (`security find-identity -v -p codesigning`).
#     A SHA-1 rather than the certificate name: a name that also matches a
#     copy in another keychain on the search list can stall on an unlock
#     prompt.
#   - a notarytool keychain profile, CHASSIS_NOTARY_PROFILE (default
#     chassis-notary): `xcrun notarytool store-credentials chassis-notary
#     --apple-id <apple id> --team-id <team id>`.
# CHASSIS_UNSIGNED=1 skips both, for a local test build that must never
# be published: --update refuses it.
#
# arm64-only (Apple Silicon), deliberately: an earlier version shipped a
# universal (arm64+x86_64) binary via lipo, roughly doubling download and
# installed size for Intel-Mac support nobody asked for. Re-add the
# x86_64 cross-build (rustup target add x86_64-apple-darwin; cargo build
# --release --target x86_64-apple-darwin; lipo -create) and bump
# distribution.xml's hostArchitectures back to "x86_64,arm64" if that's
# ever needed again.
#
# Does NOT publish anything - just builds the files into ./out/.
# Publish with, e.g.:
#   gh release create chassis-macos-vN out/chassis-macos.tar.gz out/chassis.sha256 \
#     --repo brianebert/chassis-releases --title "chassis macOS installer vN" --latest
# chassis.sha256 is required on every release going forward -
# install-chassis.sh's --check-update/--update read it from "latest", so
# a release missing it breaks the update check for anyone on that version.
#
# Requires: Xcode command line tools (codesign, notarytool).

set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."   # chassis repo root

OUT_DIR="release/out"
rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"

# Must match RELEASE_TEAM_ID in install-chassis.sh.
TEAM_ID="8LZB8WN288"
SIGN_IDENTITY="${CHASSIS_SIGN_IDENTITY:-}"
NOTARY_PROFILE="${CHASSIS_NOTARY_PROFILE:-chassis-notary}"
if [ -z "${CHASSIS_UNSIGNED:-}" ] && [ -z "$SIGN_IDENTITY" ]; then
  echo "error: set CHASSIS_SIGN_IDENTITY to the Developer ID Application SHA-1, or CHASSIS_UNSIGNED=1 for a test build" >&2
  exit 1
fi

echo "building arm64..."
cargo build --release --locked
cp target/release/bottom_up "$OUT_DIR/bottom_up"
chmod +x "$OUT_DIR/bottom_up"
file "$OUT_DIR/bottom_up"

if [ -z "${CHASSIS_UNSIGNED:-}" ]; then
  echo "signing with $SIGN_IDENTITY..."
  codesign --force --options runtime --timestamp \
    --identifier engineering.chassis.bottom_up \
    --sign "$SIGN_IDENTITY" "$OUT_DIR/bottom_up"
  codesign --verify --strict \
    -R="anchor apple generic and certificate leaf[subject.OU] = \"$TEAM_ID\"" \
    "$OUT_DIR/bottom_up"

  # A bare binary can't carry a stapled ticket, so Gatekeeper looks the
  # notarization up online for a browser download; curl downloads are
  # never quarantined and aren't checked at all.
  echo "notarizing (usually a few minutes)..."
  ditto -c -k --keepParent "$OUT_DIR/bottom_up" "$OUT_DIR/bottom_up-notarize.zip"
  NOTARY_OUT="$(xcrun notarytool submit "$OUT_DIR/bottom_up-notarize.zip" \
    --keychain-profile "$NOTARY_PROFILE" --wait 2>&1)"
  echo "$NOTARY_OUT"
  rm -f "$OUT_DIR/bottom_up-notarize.zip"
  if ! grep -q "status: Accepted" <<<"$NOTARY_OUT"; then
    echo "error: notarization was not accepted; see: xcrun notarytool log <id> --keychain-profile $NOTARY_PROFILE" >&2
    exit 1
  fi
fi

# Published alongside the tarball/.pkg as its own tiny asset so
# install-chassis.sh's --check-update/--update can compare hashes without
# downloading the full tarball just to check. Covers BOTH files that
# differ release to release (the binary, then the installer script,
# concatenated in that fixed order - matches local_combined_hash() in
# install-chassis.sh exactly) - hashing just the binary missed a
# script-only release (e.g. this very feature's first release, where the
# binary was byte-identical to the prior build but the script wasn't).
# Hashing the tarball as a whole was considered and rejected: tar/gzip
# embed mtimes, so two reproducible-source builds can produce different
# tarball bytes even with nothing real changed, which would falsely claim
# "update available" forever.
cat install-chassis.sh "$OUT_DIR/bottom_up" | shasum -a 256 | awk '{print $1}' > "$OUT_DIR/chassis.sha256"

echo "packaging tarball..."
STAGE="$OUT_DIR/chassis-macos"
mkdir -p "$STAGE"
cp "$OUT_DIR/bottom_up" "$STAGE/bottom_up"
cp install-chassis.sh "$STAGE/install-chassis.sh"
chmod +x "$STAGE/bottom_up" "$STAGE/install-chassis.sh"
tar -czf "$OUT_DIR/chassis-macos.tar.gz" -C "$OUT_DIR" chassis-macos

echo
echo "done:"
echo "  $OUT_DIR/chassis-macos.tar.gz"
echo "  $OUT_DIR/chassis.sha256"
