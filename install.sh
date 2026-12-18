#!/usr/bin/env bash
# Install FleetConsole for Linux/Omarchy and its bar widget in one step.
#
#   bash install.sh
#
# From a source checkout this downloads the matching verified release; from an
# unpacked release archive it installs the files beside the script. Run it as
# your desktop user in an Omarchy terminal. No root password is used.
set -euo pipefail

VERSION="1.4.0"
REPO="janestreetshiller/fleet-console"
TAG="omarchy-v$VERSION"
prefix=${PREFIX:-$HOME/.local}
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)

# --ask: started by the bar widget right after a marketplace install. Asks
# once; a "no" is remembered so the widget never asks again.
if [ "${1:-}" = "--ask" ]; then
  shift
  declined="${XDG_STATE_HOME:-$HOME/.local/state}/fleetconsole/setup-declined"
  echo "FleetConsole shows live CPU, RAM and disk meters in the Omarchy bar."
  echo "Setup downloads the verified FleetConsole $VERSION release and starts"
  echo "its background service (undo any time with its uninstaller)."
  echo
  if ! gum confirm "Finish setting up FleetConsole now?"; then
    mkdir -p -- "$(dirname -- "$declined")"
    : >"$declined"
    echo "Skipped. Run it later with: bash $here/install.sh"
    exit 0
  fi
  rm -f -- "$declined"
fi

# Running from the source checkout: fetch the verified release first.
if [ ! -x "$here/FleetConsole" ] || [ ! -f "$here/omarchy-plugin/manifest.json" ]; then
  if [ "${FLEETCONSOLE_BOOTSTRAP:-0}" = "1" ]; then
    echo "FleetConsole: release files are missing from $here" >&2
    exit 1
  fi
  arch=$(uname -m)
  case "$arch" in
    x86_64|aarch64) ;;
    *) echo "FleetConsole: no Linux release for architecture $arch" >&2; exit 1 ;;
  esac
  for tool in curl sha256sum tar; do
    command -v "$tool" >/dev/null 2>&1 || { echo "FleetConsole: missing $tool" >&2; exit 1; }
  done
  tmp=$(mktemp -d "${TMPDIR:-/tmp}/fleetconsole-install.XXXXXX")
  trap 'rm -rf -- "$tmp"' EXIT
  base="${FLEETCONSOLE_RELEASE_BASE:-https://github.com/$REPO/releases/download/$TAG}"
  name="FleetConsole-omarchy-$VERSION-$arch"
  echo "Downloading FleetConsole $VERSION for $arch…"
  curl -fsSL --retry 3 --connect-timeout 15 "$base/$name.tar.gz" -o "$tmp/$name.tar.gz"
  curl -fsSL --retry 3 --connect-timeout 15 "$base/$name.tar.gz.sha256" -o "$tmp/$name.tar.gz.sha256"
  (cd "$tmp" && sha256sum -c "$name.tar.gz.sha256")
  tar -xzf "$tmp/$name.tar.gz" -C "$tmp"
  FLEETCONSOLE_BOOTSTRAP=1 exec "$tmp/$name/install.sh" "$@"
fi

[ "$(uname -s)" = "Linux" ] || { echo "This installer is for Linux/Omarchy; download the macOS DMG from GitHub Releases." >&2; exit 1; }
[ "$(id -u)" -ne 0 ] || { echo "Run FleetConsole setup as your desktop user, not root." >&2; exit 1; }
for tool in systemctl python3 omarchy omarchy-shell; do
  command -v "$tool" >/dev/null 2>&1 || { echo "FleetConsole: missing $tool — is this an Omarchy desktop?" >&2; exit 1; }
done
if [ -z "${HYPRLAND_INSTANCE_SIGNATURE:-}" ]; then
  echo "FleetConsole: run this from a terminal inside your logged-in Omarchy desktop session." >&2
  exit 1
fi

app="$HOME/.local/share/fleet-console"
release="$app/releases/$VERSION"
config=${XDG_CONFIG_HOME:-$HOME/.config}
plugin="$config/omarchy/plugins/fleetconsole.bar"

install -d "$prefix/bin" "$app/releases" "$app/logs"
rm -rf -- "$release"
install -d "$release"
install -m755 "$here/FleetConsole" "$release/FleetConsole"
install -m644 "$here/LICENSE" "$release/LICENSE"
ln -sfn "releases/$VERSION" "$app/current"
install -m755 "$here/uninstall.sh" "$app/uninstall.sh"
rm -f -- "$prefix/bin/FleetConsole" "$prefix/bin/fleet-console"
ln -s "$app/current/FleetConsole" "$prefix/bin/FleetConsole"
ln -s "$app/current/FleetConsole" "$prefix/bin/fleet-console"

# A widget added through `omarchy plugin add` is a git clone that
# `omarchy plugin update` owns; leave it in place.
if [ ! -d "$plugin/.git" ]; then
  rm -rf -- "$plugin"
  install -d "$plugin/i18n"
  for file in manifest.json BarWidget.qml README.md LICENSE; do
    install -m644 "$here/omarchy-plugin/$file" "$plugin/$file"
  done
  install -m644 "$here/omarchy-plugin/i18n/en.json" "$plugin/i18n/en.json"
fi

omarchy plugin validate "$plugin"
omarchy-shell shell rescanPlugins >/dev/null
for _ in $(seq 1 40); do
  if omarchy plugin list --json 2>/dev/null | jq -e 'any(.[]; .id == "fleetconsole.bar")' >/dev/null 2>&1; then
    break
  fi
  sleep 0.05
done
omarchy bar put fleetconsole.bar --section left

install -d "$config/systemd/user"
install -m644 "$here/fleet-console.service" "$config/systemd/user/fleet-console.service"
systemctl --user daemon-reload
systemctl --user enable fleet-console.service >/dev/null
systemctl --user restart fleet-console.service

sleep 0.5
if systemctl --user is-active --quiet fleet-console.service; then
  echo
  echo "FleetConsole $VERSION is installed and running."
  echo "  Bar widget:   FleetConsole (left section, click opens the dashboard)"
  echo "  Dashboard:    $prefix/bin/FleetConsole --dashboard"
  echo "  Status file:  $HOME/.local/state/fleetconsole/bar-status.json"
  echo "  Remove:       bash $app/uninstall.sh"
else
  echo "FleetConsole: the service did not stay running. Check: systemctl --user status fleet-console.service" >&2
  exit 1
fi
