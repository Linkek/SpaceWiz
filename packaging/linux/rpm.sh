#!/usr/bin/env bash
set -euo pipefail

version=$1
output=$(realpath "$2")
repo=$(cd -- "$(dirname -- "$0")/../.." && pwd)
deb="$output/spacewiz-linux-x64.deb"

[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
[[ "$(dpkg-deb -f "$deb" Package)" == spacewiz ]]
[[ "$(dpkg-deb -f "$deb" Version)" == "$version" ]]
[[ "$(dpkg-deb -f "$deb" Architecture)" == amd64 ]]

stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT

# Keep one Linux payload. RPM derives linked dependencies from the ELF
# binaries and adds capabilities for libraries opened at runtime.
dpkg-deb --extract "$deb" "$stage/payload"
cat > "$stage/spacewiz.spec" <<SPEC
%global debug_package %{nil}
%global _build_id_links none
%global __os_install_post %{nil}

Name: spacewiz
Version: $version
Release: 1
Summary: Desktop disk-space explorer and scanner
License: LicenseRef-SpaceWiz-1.0
URL: https://linkek.github.io/SpaceWiz/
BuildArch: x86_64
Requires: libEGL.so.1()(64bit), libGL.so.1()(64bit)
Requires: libwayland-client.so.0()(64bit), libwayland-cursor.so.0()(64bit)
Requires: libX11.so.6()(64bit), libX11-xcb.so.1()(64bit), libxcb.so.1()(64bit)
Requires: libXcursor.so.1()(64bit), libXi.so.6()(64bit), libXrandr.so.2()(64bit)
Requires: libxkbcommon.so.0()(64bit), libxkbcommon-x11.so.0()(64bit), xdg-utils
Recommends: mesa-dri-drivers

%description
SpaceWiz visualizes disk usage with an interactive treemap and includes
a command-line disk-usage scanner.

%install
mkdir -p "%{buildroot}"
cp -a "\$RPM_PAYLOAD/usr" "%{buildroot}/"

%files
%{_bindir}/spacewiz
%{_bindir}/spacewiz-scan
%{_datadir}/applications/org.spacewiz.SpaceWiz.desktop
%{_datadir}/icons/hicolor/scalable/apps/org.spacewiz.SpaceWiz.svg
%dir %{_datadir}/doc/spacewiz
%license %{_datadir}/doc/spacewiz/copyright
%doc %{_datadir}/doc/spacewiz/THIRD-PARTY-NOTICES.txt
%doc %{_datadir}/doc/spacewiz/COPYRIGHT-library.html
SPEC

RPM_PAYLOAD="$stage/payload" rpmbuild -bb --define "_topdir $stage" "$stage/spacewiz.spec"
package="$stage/RPMS/x86_64/spacewiz-$version-1.x86_64.rpm"
[[ "$(rpm -qp --qf '%{NAME} %{VERSION} %{RELEASE} %{ARCH}' "$package")" == "spacewiz $version 1 x86_64" ]]
requires=$(rpm -qp --requires "$package")
grep -Fq 'libc.so.6(GLIBC_' <<< "$requires"
rpmkeys --checksig --nosignature "$package"

mkdir "$stage/check"
rpm2cpio "$package" | (cd -- "$stage/check" && cpio -id --quiet)
diff -qr "$stage/payload/usr" "$stage/check/usr"
[[ -x "$stage/check/usr/bin/spacewiz" ]]
desktop-file-validate "$stage/check/usr/share/applications/org.spacewiz.SpaceWiz.desktop"
scanner="$stage/check/usr/bin/spacewiz-scan"
[[ "$("$scanner" --version)" == "spacewiz-scan $version" ]]
python3 "$repo/scripts/check-scanner.py" "$scanner"

install -m 644 "$package" "$output/spacewiz-linux-x64.rpm"
