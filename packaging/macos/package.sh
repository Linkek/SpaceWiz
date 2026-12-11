#!/usr/bin/env bash
set -euo pipefail

case "$1" in
    aarch64-apple-darwin) platform=apple-silicon ;;
    x86_64-apple-darwin) platform=intel ;;
    *) printf 'Unexpected macOS target: %s\n' "$1" >&2; exit 1 ;;
esac
portable=$(cd -- "$2" && pwd)
mkdir -p "$3"
output=$(cd -- "$3" && pwd)
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT

app="$stage/SpaceWiz.app"
ditto "$portable/SpaceWiz.app" "$app"
install -m 755 "$portable/spacewiz-scan" "$app/Contents/MacOS/spacewiz-scan"
plutil -lint "$app/Contents/Info.plist"
codesign --force --sign - --timestamp=none "$app/Contents/MacOS/spacewiz-scan"
codesign --force --sign - --timestamp=none "$app"
codesign --verify --deep --strict "$app"
ln -s /Applications "$stage/Applications"

hdiutil create -ov -volname SpaceWiz -srcfolder "$stage" -fs HFS+ -format UDZO \
    "$output/spacewiz-macos-$platform.dmg"
