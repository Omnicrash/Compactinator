#!/bin/bash
# Runs on a Mac: builds Compactinator for Intel and Apple Silicon and wraps it in Compactinator.app.
# Usage: macos/bundle.sh [--intel-only]
set -e
cd "$(dirname "$0")/.."
source ~/.cargo/env
VERSION=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
OUT=target/mac/Compactinator.app
if [ "$1" = "--intel-only" ]; then
    cargo build --release --target x86_64-apple-darwin
    BIN=target/x86_64-apple-darwin/release/compactinator
else
    rustup target add x86_64-apple-darwin aarch64-apple-darwin >/dev/null
    cargo build --release --target x86_64-apple-darwin
    cargo build --release --target aarch64-apple-darwin
    mkdir -p target/mac
    lipo -create -output target/mac/compactinator \
        target/x86_64-apple-darwin/release/compactinator target/aarch64-apple-darwin/release/compactinator
    BIN=target/mac/compactinator
fi
rm -rf "$OUT"
mkdir -p "$OUT/Contents/MacOS" "$OUT/Contents/Resources"
cp "$BIN" "$OUT/Contents/MacOS/compactinator"
# applesauce-core is GPL-3.0, so the app as a whole is, and has to come with the license text.
cp macos/GPL-3.0.txt LICENSE "$OUT/Contents/Resources/"
sed "s/@VERSION@/$VERSION/g" macos/Info.plist > "$OUT/Contents/Info.plist"
# Not signed with a developer ID: an ad-hoc signature, so macOS runs it after "Open" the first time.
codesign --force --deep --sign - "$OUT"
echo "built $OUT ($(lipo -archs "$OUT/Contents/MacOS/compactinator"))"
