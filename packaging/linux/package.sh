#!/usr/bin/env bash
set -euo pipefail

version=$1
portable=$(realpath "$2")
mkdir -p "$3"
output=$(realpath "$3")
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT

[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
desktop=org.spacewiz.SpaceWiz
deb="$stage/deb"
docs="$deb/usr/share/doc/spacewiz"

desktop-file-validate "$portable/share/applications/$desktop.desktop"
mkdir -p "$deb/DEBIAN" "$deb/usr/bin" "$docs" "$stage/debian"
install -m 755 "$portable/spacewiz" "$portable/spacewiz-scan" "$deb/usr/bin/"
install -Dm 644 "$portable/share/applications/$desktop.desktop" "$deb/usr/share/applications/$desktop.desktop"
install -Dm 644 "$portable/share/icons/hicolor/scalable/apps/$desktop.svg" \
    "$deb/usr/share/icons/hicolor/scalable/apps/$desktop.svg"
install -m 644 "$portable/LICENSE" "$docs/copyright"
install -m 644 "$portable/THIRD-PARTY-NOTICES.txt" "$portable/COPYRIGHT-library.html" "$docs/"

cat > "$stage/debian/control" <<'CONTROL'
Source: spacewiz
Maintainer: SpaceWiz contributors <Linkek@users.noreply.github.com>

Package: spacewiz
Architecture: amd64
Description: Explore disk usage with an interactive treemap
CONTROL
dependencies=$(cd -- "$stage" && dpkg-shlibdeps -O "$deb/usr/bin/spacewiz" "$deb/usr/bin/spacewiz-scan")
dependencies=${dependencies#shlibs:Depends=}

cat > "$deb/DEBIAN/control" <<CONTROL
Package: spacewiz
Version: $version
Architecture: amd64
Section: utils
Priority: optional
Maintainer: SpaceWiz contributors <Linkek@users.noreply.github.com>
Homepage: https://linkek.github.io/SpaceWiz/
Depends: $dependencies, libegl1, libgl1, libwayland-client0, libwayland-cursor0, libx11-6, libx11-xcb1, libxcb1, libxcursor1, libxi6, libxkbcommon0, libxkbcommon-x11-0, libxrandr2, xdg-utils
Recommends: libgl1-mesa-dri
Description: Explore disk usage with an interactive treemap
 SpaceWiz includes a graphical disk-space explorer and a terminal scanner.
CONTROL

chmod 755 "$deb"
dpkg-deb --root-owner-group --build "$deb" "$output/spacewiz-linux-x64.deb"
