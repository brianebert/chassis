#!/bin/bash
# Xcode build phase: builds libchassis_ios.a for the platform being built.
# Xcode's SDKROOT and deployment variables point at iOS, which would break
# cargo's host-side build scripts, so they're cleared for cargo.
set -e
cd "$(dirname "$0")"
# The library compiles chassis's own source: link every file in ../../src
# (except lib.rs, this crate's own) into src/, so new modules come along.
for entry in ../../src/*; do
  name=$(basename "$entry")
  [ "$name" = lib.rs ] || ln -sfn "../$entry" "src/$name"
done
case "$PLATFORM_NAME" in
  iphoneos) TARGET=aarch64-apple-ios ;;
  iphonesimulator) TARGET=aarch64-apple-ios-sim ;;
  *) echo "unsupported platform $PLATFORM_NAME" >&2; exit 1 ;;
esac
env -u SDKROOT -u SDK_DIR -u IPHONEOS_DEPLOYMENT_TARGET -u MACOSX_DEPLOYMENT_TARGET -u LD -u CC -u CXX \
  IPHONEOS_DEPLOYMENT_TARGET=17.0 PATH="$HOME/.cargo/bin:/usr/bin:/bin:/usr/sbin:/sbin" \
  cargo build --release --target "$TARGET"
