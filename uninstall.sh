#!/usr/bin/env bash
# Remove the FleetConsole Linux/Omarchy app, service and bar widget.
#
#   bash ~/.local/share/fleet-console/uninstall.sh
#
# Saved configuration and state under ~/.local/state/fleetconsole are kept.
set -euo pipefail

prefix=${PREFIX:-$HOME/.local}
app="$HOME/.local/share/fleet-console"
config=${XDG_CONFIG_HOME:-$HOME/.config}
plugin="$config/omarchy/plugins/fleetconsole.bar"

if command -v systemctl >/dev/null 2>&1; then
  systemctl --user disable --now fleet-console.service >/dev/null 2>&1 || true
fi
rm -f -- "$config/systemd/user/fleet-console.service"
if command -v systemctl >/dev/null 2>&1; then
  systemctl --user daemon-reload >/dev/null 2>&1 || true
fi

if command -v omarchy >/dev/null 2>&1 && [ -d "$plugin" ]; then
  omarchy plugin disable fleetconsole.bar >/dev/null 2>&1 || true
fi
rm -rf -- "$plugin"
if command -v omarchy-shell >/dev/null 2>&1; then
  omarchy-shell shell rescanPlugins >/dev/null 2>&1 || true
fi

rm -f -- "$prefix/bin/FleetConsole" "$prefix/bin/fleet-console"
rm -rf -- "$app"
echo "FleetConsole is removed. Saved configuration and state were kept."
