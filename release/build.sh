#!/usr/bin/env bash
# Rebuilds both public install artifacts for a new chassis release:
#   - chassis-macos.tar.gz (arm64 binary + install-chassis.sh, for the
#     one-line `curl | tar | ./install-chassis.sh` terminal install)
#   - chassis-installer.pkg (double-click .pkg, user-domain only - no
#     admin password, see distribution.xml's enable_localSystem="false")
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
#   gh release create chassis-macos-vN out/chassis-macos.tar.gz out/chassis-installer.pkg \
#     out/bottom_up.sha256 \
#     --repo brianebert/chassis-releases --title "chassis macOS installer vN" --latest
# The .sha256 file is also required on every existing release going
# forward (upload it to chassis-macos-v1 too) - install-chassis.sh's
# --check-update/--update read it from "latest", so an older release
# missing it breaks the update check for anyone still on that version.
#
# Requires: Xcode command line tools (pkgbuild, productbuild).

set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."   # chassis repo root

OUT_DIR="release/out"
rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"

echo "building arm64..."
cargo build --release
cp target/release/bottom_up "$OUT_DIR/bottom_up"
chmod +x "$OUT_DIR/bottom_up"
file "$OUT_DIR/bottom_up"

# Published alongside the tarball/.pkg as its own tiny asset so
# install-chassis.sh's --check-update/--update can compare hashes without
# downloading the full tarball just to check.
shasum -a 256 "$OUT_DIR/bottom_up" | awk '{print $1}' > "$OUT_DIR/bottom_up.sha256"

echo "packaging tarball..."
STAGE="$OUT_DIR/chassis-macos"
mkdir -p "$STAGE"
cp "$OUT_DIR/bottom_up" "$STAGE/bottom_up"
cp install-chassis.sh "$STAGE/install-chassis.sh"
chmod +x "$STAGE/bottom_up" "$STAGE/install-chassis.sh"
tar -czf "$OUT_DIR/chassis-macos.tar.gz" -C "$OUT_DIR" chassis-macos

echo "packaging .pkg (user-domain only, no admin password)..."
PAYLOAD="$OUT_DIR/pkg-payload-root/Library/Application Support/chassis/pkg"
mkdir -p "$PAYLOAD"
cp "$OUT_DIR/bottom_up" "$PAYLOAD/bottom_up"
cp install-chassis.sh "$PAYLOAD/install-chassis.sh"
chmod +x "$PAYLOAD/bottom_up" "$PAYLOAD/install-chassis.sh"

pkgbuild --root "$OUT_DIR/pkg-payload-root" \
  --scripts release/scripts \
  --identifier engineering.chassis.installer \
  --version 1.0 \
  --install-location "/" \
  "$OUT_DIR/chassis-component.pkg"

productbuild --distribution release/distribution.xml \
  --package-path "$OUT_DIR" \
  "$OUT_DIR/chassis-installer.pkg"

echo
echo "done:"
echo "  $OUT_DIR/chassis-macos.tar.gz"
echo "  $OUT_DIR/chassis-installer.pkg"
echo "  $OUT_DIR/bottom_up.sha256"
