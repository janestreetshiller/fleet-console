# FleetConsole Omarchy bar plugin

The Omarchy bar widget for FleetConsole. It shows the tray app's live CPU
and RAM meters, turns urgent when an agent awaits your answer, dims when
the controller is offline, and opens the FleetConsole dashboard on click.

Install the plugin and the app:

```sh
cp -r rust/fleet-console/omarchy-plugin ~/.config/omarchy/plugins/algorithm.fleet
omarchy plugin validate ~/.config/omarchy/plugins/algorithm.fleet
omarchy bar put algorithm.fleet --section right
```

`FleetConsole` must be on `PATH` (`~/.local/bin` works). The widget reads
`~/.local/state/fleetconsole/bar-status.json`, which the app rewrites
atomically (0600) on every sampler tick and controller snapshot — the
widget runs no probes of its own. Clicking runs
`FleetConsole --dashboard=overview`; when the tray app is already
resident, the second launch hands the request to it over SIGUSR1 and
exits, so exactly one instance ever holds the tray. Right-click opens
the Quick View popover the same way.
