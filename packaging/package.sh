#!/usr/bin/env bash
# Builds the app and packs it in dist/.
# Usage: packaging/package.sh PLATFORM TARGET...
#   packaging/package.sh macos-universal aarch64-apple-darwin x86_64-apple-darwin
#   packaging/package.sh linux-x86_64 x86_64-unknown-linux-gnu
#   packaging/package.sh windows-x86_64 x86_64-pc-windows-msvc
set -euo pipefail
cd "$(dirname "$0")/.."

platform=$1
shift
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
name="copydb-$version-$platform"
out="dist/$name"
exe=""
case $platform in windows-*) exe=.exe ;; esac

# Oldest macOS supported by the binaries
export MACOSX_DEPLOYMENT_TARGET=11.0

# A single call, so that cargo builds the architectures in parallel
cargo build --release --locked "${@/#/--target=}"

rm -rf "$out"
mkdir -p "$out"
cp README.md LICENSE "$out/"

# install_bin NAME DESTINATION: merges the architectures when there are several
install_bin() {
    local files=()
    for target in "${targets[@]}"; do files+=("target/$target/release/$1$exe"); done
    if [ ${#files[@]} -gt 1 ]; then
        lipo -create -output "$2" "${files[@]}"
    else
        cp "${files[0]}" "$2"
    fi
}
targets=("$@")

case $platform in
macos-*)
    app="$out/Copydb.app/Contents"
    mkdir -p "$app/MacOS" "$app/Resources"
    install_bin copydb "$app/MacOS/copydb"
    sed "s/@VERSION@/$version/g" packaging/Info.plist > "$app/Info.plist"
    cp icon/copydb.icns "$app/Resources/"
    # Ad hoc signature: required on Apple Silicon, but not a notarization
    codesign --force --sign - "$out/Copydb.app"
    codesign --verify --strict "$out/Copydb.app"
    # Shortcut onto which the application is dragged to install it
    ln -s /Applications "$out/Applications"
    # hdiutil sometimes fails with “Resource busy” on the GitHub machines
    for try in 1 2 3; do
        hdiutil create -quiet -ov -volname "Copydb $version" -srcfolder "$out" -fs HFS+ -format UDZO "dist/$name.dmg" && break
        [ "$try" -lt 3 ] || exit 1
        sleep 5
    done
    hdiutil verify -quiet "dist/$name.dmg"
    ;;
windows-*)
    # The first one is for terminals and scripts, the second one opens the app
    install_bin copydb "$out/copydb.exe"
    install_bin copydb-gui "$out/copydb-gui.exe"
    (cd dist && 7z a -bso0 "$name.zip" "$name")
    ;;
*)
    install_bin copydb "$out/copydb"
    cp packaging/copydb.desktop icon/copydb.png "$out/"
    tar -C dist -czf "dist/$name.tar.gz" "$name"
    ;;
esac
ls -l dist
