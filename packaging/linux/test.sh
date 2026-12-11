#!/usr/bin/env bash
set -euo pipefail

version=$1
dist=$(cd -- "$2" && pwd)
repo=$(cd -- "$(dirname -- "$0")/../.." && pwd)
fixture=$(mktemp -d)
trap 'rm -rf -- "$fixture"' EXIT

deb="$dist/spacewiz-linux-x64.deb"
desktop=org.spacewiz.SpaceWiz
[[ "$(dpkg-deb -f "$deb" Architecture)" == amd64 ]]
[[ "$(dpkg-deb -f "$deb" Version)" == "$version" ]]
sudo apt-get install -y "$deb"
[[ "$(dpkg-query -W -f='${db:Status-Status} ${Version}' spacewiz)" == "installed $version" ]]
desktop-file-validate "/usr/share/applications/$desktop.desktop"
cmp "$repo/assets/spacewiz.svg" "/usr/share/icons/hicolor/scalable/apps/$desktop.svg"
cmp "$repo/LICENSE" /usr/share/doc/spacewiz/copyright
[[ -s /usr/share/doc/spacewiz/THIRD-PARTY-NOTICES.txt && -s /usr/share/doc/spacewiz/COPYRIGHT-library.html ]]
[[ "$(/usr/bin/spacewiz-scan --version)" == "spacewiz-scan $version" ]]
python3 "$repo/scripts/check-scanner.py" /usr/bin/spacewiz-scan

mkdir "$fixture/home" "$fixture/scan"
mkdir -m 700 "$fixture/runtime"
printf 'SpaceWiz' > "$fixture/scan/sample.txt"
env -u WAYLAND_DISPLAY HOME="$fixture/home" XDG_RUNTIME_DIR="$fixture/runtime" LIBGL_ALWAYS_SOFTWARE=1 \
    xvfb-run -a bash -se -- "$fixture/scan" "$version" <<'SMOKE'
/usr/bin/spacewiz "$1" &
app=$!
trap 'kill "$app" 2>/dev/null || true; wait "$app" 2>/dev/null || true' EXIT
for ((attempt = 0; attempt < 120; attempt++)); do
    kill -0 "$app"
    title="$(xdotool search --all --onlyvisible --pid "$app" --name '^SpaceWiz ' getwindowname 2>/dev/null || true)"
    if [[ "$title" == "SpaceWiz $2" ]]; then
        printf 'Installed DEB mapped window: %s\n' "$title"
        exit 0
    fi
    sleep 0.25
done
printf 'Timed out waiting for the installed SpaceWiz %s window.\n' "$2" >&2
exit 1
SMOKE

bash "$repo/packaging/test-install.sh" "$version" "$dist" spacewiz-x86_64-unknown-linux-gnu.tar.gz
