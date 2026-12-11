#!/usr/bin/env bash
set -euo pipefail

version=$1
dist=$(cd -- "$2" && pwd)
asset=$3
repo=$(cd -- "$(dirname -- "$0")/.." && pwd)
fixture=$(mktemp -d)
trap 'rm -rf -- "$fixture"' EXIT

mkdir "$fixture/tools" "$fixture/home with spaces"
export HOME="$fixture/home with spaces"
export XDG_DATA_HOME="$fixture/data"
export INSTALL_TEST_ASSET="$asset" INSTALL_TEST_DIST="$dist"
export INSTALL_TEST_MANIFEST="$fixture/SHA256SUMS.txt"

# Supply the just-built package through the same URL and output arguments used by curl.
cat > "$fixture/tools/curl" <<'SH'
#!/bin/sh
set -eu
base=https://github.com/Linkek/SpaceWiz/releases/${INSTALL_TEST_RELEASE}
while [ "$#" -gt 0 ]; do
    case "$1" in
        --disable|-fLsS) shift ;;
        --proto|--proto-redir)
            [ "$2" = '=https' ]
            shift 2
            ;;
        --retry) shift 2 ;;
        -o) output=$2; shift 2 ;;
        "$base/SHA256SUMS.txt") payload=$INSTALL_TEST_MANIFEST; shift ;;
        "$base/$INSTALL_TEST_ASSET") payload=$INSTALL_TEST_DIST/$INSTALL_TEST_ASSET; shift ;;
        *) printf 'Unexpected curl argument: %s\n' "$1" >&2; exit 1 ;;
    esac
done
cp "$payload" "$output"
SH
chmod +x "$fixture/tools/curl"
export PATH="$fixture/tools:$PATH"

export INSTALL_TEST_RELEASE=latest/download
printf '%064d  %s\n' 0 "$asset" > "$INSTALL_TEST_MANIFEST"
if sh "$repo/install.sh" > "$fixture/failed-install.log" 2>&1; then
    printf 'The installer accepted a package with a mismatched checksum.\n' >&2
    exit 1
fi
grep -F 'The downloaded package failed SHA-256 verification.' "$fixture/failed-install.log"
[[ ! -e "$HOME/.local" && ! -e "$HOME/Applications" && ! -e "$XDG_DATA_HOME" ]]

(
    cd -- "$dist"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$asset"
    else
        shasum -a 256 "$asset"
    fi
) > "$INSTALL_TEST_MANIFEST"
sh "$repo/install.sh"
export INSTALL_TEST_RELEASE=download/v$version
sh "$repo/install.sh" --version "v$version"

case "$asset" in
    *.tar.gz)
        desktop=org.spacewiz.SpaceWiz
        launcher="$XDG_DATA_HOME/applications/$desktop.desktop"
        desktop-file-validate "$launcher"
        grep -Fx "Exec=\"$HOME/.local/bin/spacewiz\"" "$launcher"
        cmp "$repo/assets/spacewiz.svg" "$XDG_DATA_HOME/icons/hicolor/scalable/apps/$desktop.svg"
        cmp "$repo/LICENSE" "$XDG_DATA_HOME/doc/spacewiz/LICENSE"
        [[ -x "$HOME/.local/bin/spacewiz" ]]
        ;;
    *.dmg)
        app="$HOME/Applications/SpaceWiz.app"
        codesign --verify --deep --strict "$app"
        [[ "$(readlink "$HOME/.local/bin/spacewiz-scan")" == "$app/Contents/MacOS/spacewiz-scan" ]]
        ;;
esac
[[ "$("$HOME/.local/bin/spacewiz-scan" --version)" == "spacewiz-scan $version" ]]
printf 'Verified user installation, pinned reinstall, and checksum rejection for %s.\n' "$asset"
