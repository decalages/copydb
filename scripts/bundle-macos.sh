#!/bin/bash
# Builds target/Copydb.app for this Mac. packaging/package.sh makes the published files.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --release --bin copydb
# Assembled elsewhere and swapped in, so that a running copy is not disturbed.
finished=target/Copydb.app
app=target/bundle/Copydb.app
rm -rf target/bundle
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp icon/copydb.icns "$app/Contents/Resources/copydb.icns"
cp target/release/copydb "$app/Contents/MacOS/copydb"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
sed "s/@VERSION@/$version/g" packaging/Info.plist > "$app/Contents/Info.plist"
codesign --force --sign - "$app"
rm -rf "$finished"
mv "$app" "$finished"
echo "Built $finished"
