#!/usr/bin/env bash
set -euo pipefail

version=$1
case "$2" in
    aarch64-apple-darwin) platform=apple-silicon; arch=arm64 ;;
    x86_64-apple-darwin) platform=intel; arch=x86_64 ;;
    *) printf 'Unexpected macOS target: %s\n' "$2" >&2; exit 1 ;;
esac
dist=$(cd -- "$3" && pwd)
repo=$(cd -- "$(dirname -- "$0")/../.." && pwd)
fixture=$(mktemp -d)
mounted=
cleanup() {
    if [[ -z "$mounted" ]] || hdiutil detach "$mounted"; then
        rm -rf -- "$fixture"
    fi
}
trap cleanup EXIT

asset="spacewiz-macos-$platform.dmg"
mkdir "$fixture/mount" "$fixture/home" "$fixture/scan"
printf 'SpaceWiz' > "$fixture/scan/sample.txt"
hdiutil attach -nobrowse -readonly -mountpoint "$fixture/mount" "$dist/$asset"
mounted="$fixture/mount"
app="$mounted/SpaceWiz.app"
contents="$app/Contents"
[[ "$(readlink "$mounted/Applications")" == /Applications ]]
[[ "$(plutil -extract CFBundleIdentifier raw -o - "$contents/Info.plist")" == org.spacewiz.SpaceWiz ]]
[[ "$(lipo -archs "$contents/MacOS/spacewiz")" == "$arch" ]]
[[ "$(lipo -archs "$contents/MacOS/spacewiz-scan")" == "$arch" ]]
codesign --verify --deep --strict "$app"
cmp "$repo/assets/spacewiz.icns" "$contents/Resources/SpaceWiz.icns"
cmp "$repo/LICENSE" "$contents/Resources/LICENSE"
[[ -s "$contents/Resources/THIRD-PARTY-NOTICES.txt" && -s "$contents/Resources/COPYRIGHT-library.html" ]]
[[ "$("$contents/MacOS/spacewiz-scan" --version)" == "spacewiz-scan $version" ]]
python3 "$repo/scripts/check-scanner.py" "$contents/MacOS/spacewiz-scan"
ditto "$app" "$fixture/SpaceWiz.app"
swift "$repo/scripts/smoke-macos-desktop.swift" "$fixture" "$version"
hdiutil detach "$mounted"
mounted=

bash "$repo/packaging/test-install.sh" "$version" "$dist" "$asset"
