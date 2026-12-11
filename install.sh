#!/bin/sh
set -eu

fail() {
    printf 'SpaceWiz install: %s\n' "$*" >&2
    exit 1
}

usage() {
    printf '%s\n' 'Usage: sh install.sh [--version vX.Y.Z]'
}

base=https://github.com/Linkek/SpaceWiz/releases
source=$base/latest/download
case "$#" in
    0) ;;
    1)
        [ "$1" = --help ] || fail "$(usage)"
        usage
        exit 0
        ;;
    2)
        [ "$1" = --version ] || fail "$(usage)"
        printf '%s\n' "$2" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+$' ||
            fail 'Use a release tag in vX.Y.Z format.'
        # A tag must be a single path component.
        case "$2" in *[!v0-9.]*) fail 'Use a release tag in vX.Y.Z format.' ;; esac
        source=$base/download/$2
        ;;
    *) fail "$(usage)" ;;
esac

case "$(uname -s):$(uname -m)" in
    Linux:x86_64) asset=spacewiz-x86_64-unknown-linux-gnu.tar.gz ;;
    Darwin:arm64) asset=spacewiz-macos-apple-silicon.dmg ;;
    Darwin:x86_64)
        if [ "$(sysctl -in sysctl.proc_translated 2>/dev/null || true)" = 1 ]; then
            asset=spacewiz-macos-apple-silicon.dmg
        else
            asset=spacewiz-macos-intel.dmg
        fi
        ;;
    *) fail 'Supported platforms are Linux x64 and macOS Intel or Apple Silicon.' ;;
esac

case "${HOME:-}" in /*) ;; *) fail 'Set HOME to an absolute path.' ;; esac
bin=$HOME/.local/bin
scratch=$(mktemp -d)
install_work=
install_lock=
app=
mounted=
created_scanner=
cleanup() {
    if [ -n "$install_work" ]; then
        if [ -e "$install_work/previous.app" ] && [ ! -e "$app" ]; then
            mv "$install_work/previous.app" "$app" ||
                printf 'Previous SpaceWiz app retained at %s/previous.app.\n' "$install_work" >&2
        fi
        if [ ! -e "$install_work/previous.app" ] || [ -e "$app" ]; then
            rm -rf "$install_work"
        fi
    fi
    if [ -n "$created_scanner" ] && [ ! -e "$app" ]; then rm -f "$created_scanner"; fi
    if [ -n "$install_lock" ]; then rmdir "$install_lock"; fi
    if [ -n "$mounted" ] && ! hdiutil detach "$mounted" -quiet; then
        printf 'SpaceWiz image is still mounted at %s.\n' "$mounted" >&2
    else
        rm -rf "$scratch"
    fi
}
trap cleanup 0
trap 'exit 1' HUP INT TERM

download() {
    curl --disable --proto '=https' --proto-redir '=https' --retry 3 -fLsS "$source/$1" -o "$scratch/$1"
}
download SHA256SUMS.txt
expected=$(awk -v asset="$asset" '$2 == asset || $2 == "*" asset { print tolower($1) }' "$scratch/SHA256SUMS.txt")
if [ "${#expected}" -ne 64 ]; then fail 'The release must provide one SHA-256 checksum for this package.'; fi
case "$expected" in *[!0-9a-f]*) fail 'The release contains an invalid SHA-256 checksum.' ;; esac

download "$asset"
if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum < "$scratch/$asset")
else
    actual=$(shasum -a 256 < "$scratch/$asset")
fi
[ "$expected" = "${actual%% *}" ] || fail 'The downloaded package failed SHA-256 verification.'

acquire_lock() {
    mkdir "$1" || fail "An installation is active in ${1%/*}."
    install_lock=$1
}

case "$asset" in
    *.tar.gz)
        data=${XDG_DATA_HOME:-"$HOME/.local/share"}
        case "$data" in /*) ;; *) data="$HOME/.local/share" ;; esac
        desktop=org.spacewiz.SpaceWiz
        launcher=share/applications/$desktop.desktop
        icon=share/icons/hicolor/scalable/apps/$desktop.svg
        payload=$scratch/payload
        mkdir "$payload"
        tar -xzf "$scratch/$asset" -C "$payload" \
            spacewiz spacewiz-scan LICENSE THIRD-PARTY-NOTICES.txt COPYRIGHT-library.html "$launcher" "$icon"
        for file in spacewiz spacewiz-scan LICENSE THIRD-PARTY-NOTICES.txt COPYRIGHT-library.html "$launcher" "$icon"; do
            if [ ! -f "$payload/$file" ] || [ -L "$payload/$file" ]; then
                fail "The package does not contain a regular file at $file."
            fi
        done

        executable=$(printf '%s\n' "$bin/spacewiz" |
            sed 's/\\/\\\\/g; s/["$`]/\\&/g; s/\\/\\\\/g; s/%/%%/g')
        while IFS= read -r line; do
            case "$line" in
                Exec=*) printf 'Exec="%s"\n' "$executable" ;;
                *) printf '%s\n' "$line" ;;
            esac
        done < "$payload/$launcher" > "$scratch/launcher.desktop"

        install -d "$bin"
        acquire_lock "$bin/.spacewiz-install.lock"
        install -d "$data/applications" "$data/icons/hicolor/scalable/apps" "$data/doc/spacewiz"
        install -m 755 "$payload/spacewiz" "$payload/spacewiz-scan" "$bin/"
        install -m 644 "$payload/$icon" "$data/icons/hicolor/scalable/apps/"
        install -m 644 "$payload/LICENSE" "$payload/THIRD-PARTY-NOTICES.txt" "$payload/COPYRIGHT-library.html" "$data/doc/spacewiz/"
        install -m 644 "$scratch/launcher.desktop" "$data/applications/$desktop.desktop"
        printf 'SpaceWiz is available from the application menu or at %s/spacewiz.\n' "$bin"
        ;;
    *.dmg)
        mkdir "$scratch/mount"
        hdiutil attach -nobrowse -readonly -mountpoint "$scratch/mount" "$scratch/$asset" >/dev/null
        mounted=$scratch/mount
        applications=$HOME/Applications
        app=$applications/SpaceWiz.app
        install -d "$applications"
        acquire_lock "$applications/.spacewiz-install.lock"
        if [ -e "$app" ] || [ -L "$app" ]; then
            if [ ! -d "$app" ] || [ -L "$app" ]; then fail "An unrelated application already exists at $app."; fi
            existing_id=$(/usr/libexec/PlistBuddy -c 'Print CFBundleIdentifier' "$app/Contents/Info.plist" 2>/dev/null || true)
            [ "$existing_id" = org.spacewiz.SpaceWiz ] || fail "An unrelated application already exists at $app."
        fi
        scanner=$bin/spacewiz-scan
        scanner_target=$app/Contents/MacOS/spacewiz-scan
        if [ -e "$scanner" ] || [ -L "$scanner" ]; then
            if [ ! -L "$scanner" ] || [ "$(readlink "$scanner")" != "$scanner_target" ]; then
                fail "An unrelated command already exists at $scanner."
            fi
        fi
        install_work=$(mktemp -d "$applications/.spacewiz.XXXXXXXX")
        ditto "$mounted/SpaceWiz.app" "$install_work/SpaceWiz.app"
        codesign --verify --deep --strict "$install_work/SpaceWiz.app"
        [ -x "$install_work/SpaceWiz.app/Contents/MacOS/spacewiz-scan" ] ||
            fail 'The application does not contain the terminal scanner.'

        install -d "$bin"
        if [ ! -L "$scanner" ]; then
            ln -s "$scanner_target" "$scanner"
            created_scanner=$scanner
        fi
        if [ -e "$app" ]; then mv "$app" "$install_work/previous.app"; fi
        mv "$install_work/SpaceWiz.app" "$app" || fail "Could not move SpaceWiz into $applications."
        printf 'SpaceWiz is available at %s.\n' "$app"
        ;;
esac
printf 'Run "%s/spacewiz-scan" --help, or add "%s" to PATH.\n' "$bin" "$bin"
