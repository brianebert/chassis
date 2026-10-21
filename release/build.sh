#!/usr/bin/env bash
# Rebuilds both public install artifacts for a new chassis release:
#   - chassis-macos.tar.gz (universal binary + install-chassis.sh, for the
#     one-line `curl | tar | ./install-chassis.sh` terminal install)
#   - chassis-installer.pkg (double-click .pkg, user-domain only - no
#     admin password, see distribution.xml's enable_localSystem="false")
#
# Does NOT publish anything - just builds the two files into ./out/.
# Publish with, e.g.:
#   gh release create chassis-macos-vN out/chassis-macos.tar.gz out/chassis-installer.pkg \
#     --repo brianebert/chassis-releases --title "chassis macOS installer vN" --latest
#
# Requires: rustup target add x86_64-apple-darwin (one-time, this machine
# is arm64-only so the x86_64 slice must be cross-compiled), Xcode command
# line tools (lipo, pkgbuild, productbuild).

set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."   # chassis repo root

OUT_DIR="release/out"
rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"

echo "building arm64..."
cargo build --release
echo "building x86_64..."
cargo build --release --target x86_64-apple-darwin

echo "creating universal binary..."
lipo -create \
  target/release/bottom_up \
  target/x86_64-apple-darwin/release/bottom_up \
  -output "$OUT_DIR/bottom_up"
chmod +x "$OUT_DIR/bottom_up"
lipo -info "$OUT_DIR/bottom_up"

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
