# FleetConsole Omarchy bar plugin

The Omarchy bar widget for FleetConsole. It shows the tray app's live CPU
and RAM meters, turns urgent while an agent awaits your answer, dims while
the controller is offline, and opens the FleetConsole dashboard on click.

## Install

On an Omarchy desktop, run the repository installer once:

```sh
curl -fsSL https://raw.githubusercontent.com/janestreetshiller/fleet-console/main/install.sh -o /tmp/fleetconsole-install.sh
bash /tmp/fleetconsole-install.sh
```

It downloads the signed/checksummed Linux release, installs the GPUI
FleetConsole tray app and service under `~/.local`, installs this plugin as
`fleetconsole.bar`, validates it, places it on the bar (keeping an existing
placement), and starts the user service. It needs no root password.

Manual plugin-only install from a checkout:

```sh
omarchy plugin validate rust/fleet-console/omarchy-plugin
cp -r rust/fleet-console/omarchy-plugin ~/.config/omarchy/plugins/fleetconsole.bar
omarchy-shell shell rescanPlugins
omarchy bar put fleetconsole.bar --section left
```

## Dependencies

- Omarchy with the Quickshell shell and the `omarchy` / `omarchy-shell` CLI.
- The FleetConsole GPUI tray app with `FleetConsole` on `PATH`
  (`~/.local/bin` works); the installer puts it there.
- `python3` is not needed by this widget; it reads
  `~/.local/state/fleetconsole/bar-status.json`, written atomically (0600)
  by the app on every sampler tick.

## Usage

Left click opens the dashboard; right click opens Quick View. When the tray
app is already running, the second launch hands the request to it and
exits, so one instance owns the tray.

## Removal

```sh
bash ~/.local/share/fleet-console/uninstall.sh
```

This stops the service, removes the app links and restores the bar layout.
Saved configuration under `~/.local/state/fleetconsole` is kept.
