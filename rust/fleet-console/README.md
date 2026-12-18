# FleetConsole — production GPUI app (Linux/Omarchy)

The production rebuild of FleetConsole in GPUI (Rust), per the parity
list in the repo `WORKLOG.md`. It replaces the two experimental front ends that never shipped — the
`fleet-gpui` desktop client and the `fleet-tui` terminal client — both removed
with their shared `fleet-ui-core` view models when the ecosystem standardised
on one GPUI app per product (owner decision, 2026-11-24). This crate is the
Linux/Omarchy tray app; the signed Swift 1.3.1 app remains the macOS download.

Install on Omarchy from the repository root with `install.sh` (one command; it
also installs and places the `fleetconsole.bar` plugin). To build locally:

```sh
cargo build --manifest-path rust/Cargo.toml --locked --release -p fleet-console
Scripts/package-linux-omarchy.sh
```

What exists in this scaffold:

- Identity: bundle id `com.fleetconsole.app`, name/executable
  `FleetConsole`, version 1.3.0. macOS bundle assembled by
  `scripts/build-macos-app.sh` from `macos/Info.plist` (`LSUIElement true`).
- Launch: the app lives in the macOS menubar / Linux system tray
  and stays resident with zero windows open.
- A second packaged macOS launch activates the existing app. An explicit
  dashboard request goes to that instance before the second process opens
  configuration or connects to fleetd. `--review` opens Overview; a
  Boolean `FleetConsoleReviewBuild` plist flag also enables a Dock icon.
- The packaged macOS app shows Welcome on first launch unless skipped.
  Replay Welcome is in the status-item menu. After notification permission
  is granted, only fresh unseen problems and requests awaiting an answer
  produce audible system notifications; the initial mailbox is silent.
  Review launches and isolated state roots skip automatic onboarding.
- A normal packaged macOS launch registers the bundled `fleetd` agent if
  needed. An enabled agent is left running; if approval is pending, the
  app logs the System Settings location and does not register again.
- Linux: click the tray meters to open Stats, Cluster, UUID Map and Lock
  (keys 1–4). The five bars show CPU, GPU, root storage use, download
  and upload. Hover for exact rates. Stats also shows disk I/O and
  available GPU readings. Cluster refreshes devices through fleetd.
  The UUID Map can label local processes and reported remote services
  and link tags across devices. Tags are local metadata, not process
  control. Untagging removes the associated links.
  The map starts locked. Use fingerprint verification or the desktop
  owner prompt (system PIN if offered). A missing verifier or policy
  leaves the map locked. The app does not import a separate tray PIN.
  Press L to lock immediately. Loss of focus, returning to Stats or
  Cluster, closing the panel, or one minute elapsed also locks the map.
- macOS: three meter columns (CPU / RAM / DISK) with live local
  readings; a click toggles the 480pt popover, which shows the fleet
  status line, the Quick View instrument strip (CPU and Memory retro
  gauges, Disk cell grid, Network rate bars), a Dashboard button, and
  Quit; a Quit item also sits in the tray menu (Linux) / right-click
  menu (macOS), and on Cmd-Q / Ctrl-Q.
- Dashboard (`src/dashboard.rs`): eight tabs — Overview, Processes,
  Devices, Storage, Services, Events, Launch Services and Local activity.
  Click a tab, cycle with Ctrl-Tab / Ctrl-Shift-Tab, or use Ctrl-1 to Ctrl-8
  (also Cmd on macOS). Overview, Services, and Events render the controller
  snapshot; Processes shows the top local processes from a configurable
  sampler (4 seconds by default) with per-process charts and the group
  ontology; Devices lists the fleet with a map per device; Storage lists
  mounted disks; Launch Services reads `launchctl list` (macOS) or
  `systemctl --user` (Linux).
- Process charts (`src/process_history.rs`, `src/charts.rs`): every
  sampler frame lands in a bounded rolling history. Select a process
  (click a row or press ↓ / ↑) to open its detail card: live CPU percent
  and memory footprint area charts over the last 120 samples, current and
  peak memory, and an **Assign to** row that files the process into a
  group. Each list row carries a live sparkline colored by its group.
- Group ontology (`src/groups.rs`): groups are named buckets of substring
  patterns over process names (case-insensitive). Press F2 on Processes
  (or **Group ontology…**) to open the editor; Enter saves a row and
  **Apply & save** writes `ui.groups` back into config.json atomically.
  Group colors are stable, the chips row shows live per-group process
  counts, CPU and memory totals, and clicking a chip filters the list.
  Unmatched processes collect under **Other**.
- Fleet devices (`src/devices.rs`, `src/devices_panel.rs`, crate
  `fleet-helper`): the Devices tab lists every configured computer — the
  local machine live from the sampler, remote machines probed over SSH
  through the read-only `fleet-helper` collector (new crate, prints one
  JSON document, accepts no other arguments). Selecting a device shows its
  own map view (processes colored by group, listeners linked by process
  id) plus pairing: **Generate device key…** creates an ed25519 keypair
  under the state root (private half 0600 in a 0700 directory, never read
  or displayed), **Install key** appends a forced-command authorized_keys
  line that can only run `fleet-helper --json` with all forwarding and
  pty disabled, and **Copy helper binary** stages the collector over scp.
  SSH runs in BatchMode with a connect timeout, `IdentitiesOnly` and
  sanitized arguments; probes are bounded by a wall-clock timeout.
  **Link a device…** (or F2 on Devices) saves the device into
  config.json.
- Overview's native **Agent awareness map** separates recorded owners,
  registered services, verified process group leaders, observed group
  listeners, and unlinked detected sessions. Drag empty space to pan,
  use the zoom controls or **Fit all**, and select a card to inspect its
  evidence and follow recorded relationships. The map limits displayed
  cards on large snapshots; Services, Processes, and Events remain
  reachable from Overview diagnostics.
- Map lines show registry ownership, verified leaders, or observed group
  listeners—not session ownership, connections, or dependencies. A
  leader requires fleetd to match the recorded PID, process group, and
  start signature; a recorded PID or group liveness alone is not enough.
  Overview labels retained snapshots when live evidence is unavailable.
  Live evidence expires after three controller ticks, measured from each
  observation.
- The Omarchy bar plugin (`omarchy-plugin/`): a bar widget that mirrors
  the tray app's meters. The app rewrites `bar-status.json` (0600,
  atomic) in the state directory on every sample and snapshot; the
  widget reads it with a file watcher and shows CPU/RAM glyphs, the
  device fleet count in the tooltip, the urgent color while an agent
  awaits an answer, and a dimmed label while the controller is offline.
  Click runs `FleetConsole --dashboard=…`; a second launch hands the
  request to the resident instance over SIGUSR1 (pid file plus handoff
  file under `$XDG_RUNTIME_DIR/fleetconsole/`), so exactly one instance
  holds the tray. The root `install.sh` validates the plugin, installs it
  as `fleetconsole.bar`, and places it on the bar; the widget ships i18n
  strings and follows the shell language. Manual install:
  `omarchy plugin validate omarchy-plugin` from this directory, copy it to
  `~/.config/omarchy/plugins/fleetconsole.bar`, run
  `omarchy-shell shell rescanPlugins`, then
  `omarchy bar put fleetconsole.bar --section left`.
- Configuration: **Edit Configuration** opens the installed `config.json`
  in an editor; **Reveal Logs** opens the installed log folder. On macOS
  these are under `~/Library/Application Support/FleetConsole` and
  `~/Library/Logs/FleetConsole` respectively. `FLEETCONSOLE_STATE_ROOT`
  replaces `~` and preserves the same `Library` paths. Changes, atomic
  replacements, and deletion are
  picked up live without restarting the controller. A missing file
  uses defaults; a file that cannot be read or parsed also uses
  defaults and shows the error in Quick View and Dashboard.
  `ui.sections.agents`, `ui.sections.processes`, and `ui.sections.services`
  control their existing menu entries, not Dashboard navigation.
  `ui.intervals.processSampleSec` sets the live process sampler cadence
  (minimum 2 seconds). Other section keys and `networkRefreshSec`
  do not yet have corresponding GPUI destinations or probes.
- Controller connection (`src/controller.rs`, `src/snapshot.rs`): a
  thread subscribes to fleetd over the owner-only Unix socket and
  streams snapshots in, reconnecting with the Swift backoff (0.5s
  doubling to a 5s cap). The menubar title appends the Swift alert text
  (`Offline`, or `!N` for awaiting replies or attention) tinted red or
  orange, the tooltip carries the counts line, agent profile lines,
  next-lease line, and daemon uptime, and opening the popover sends
  markSeen and refreshDevices, all derived with the Swift rules.
- Local sampling (`src/sampler.rs`): a sampler thread reads this
  machine every 2 seconds (8 seconds when the dashboard is inactive)
  and feeds the menubar status item (macOS),
  the tray title/menu/tooltip text (Linux), and the popover meter row.
  Until the first sample lands, and for any single reading a platform
  cannot produce, that meter shows `—`. Percents are rounded integers,
  matching the Swift format `Int((share * 100).rounded())`. Definitions
  copy the Swift build (`Sources/FleetConsoleApp/Probes/SystemMetrics.swift`,
  menubar wiring in `AppModel.fleetMeters`): CPU is total busy share
  from processor-tick deltas (user + system + nice over all ticks,
  i.e. 1 minus idle share; the first tick read only primes the delta,
  exactly as in Swift); RAM on macOS is
  (app + wired + compressed) / total physical memory from
  `host_statistics64`, where app is active + inactive + speculative
  minus (external + purgeable), clamped to the total; RAM elsewhere is
  sysinfo used / total (Linux: MemTotal minus MemAvailable over
  MemTotal); DISK is (total - available) / total for the volume mounted
  at `/`, the root/startup volume. CPU and the non-macOS readings come
  from the sysinfo crate, already a workspace dependency.
- `--popover` opens the popover at launch (verification aid);
  `--identity` and `--version` print and exit.

Platform bridges, kept as small as the platforms allow:

- macOS (`src/main.rs`, `mod mac_status`): GPUI 0.2 has no status-item API
  and hardcodes the Regular activation policy, so a small Objective-C
  bridge installs the `NSStatusItem` (autosave name
  `com.fleetconsole.item.fleet`) and sets the Accessory policy.
- Linux (`mod linux_tray`): GPUI 0.2 has no tray at all, so the crate
  publishes a StatusNotifierItem with ksni — pure Rust over the session
  D-Bus, blocking API on its own thread, clicks forwarded on a channel.

## Local activity

Open **Local activity** from the tray or menu bar, press Ctrl-7 / Cmd-7, or run
`FleetConsole --dashboard=activity`. Use the arrow keys to select Storage, CPU,
GPU or Agent output. Click the named action or press Enter. Escape requests cancellation
before the change. The result shows the verified change and a receipt ID.
A budget change is not a promise that system load went down.
In Processes, type a name or PID to filter, press Escape to clear it,
and use Tab or the sort button to switch between CPU and memory.

On Linux, start a **new** foreground job with `fleet-agent run --grant-cpu
600 -- /path/to/agent ARG ...`. The number is the deadline in seconds
(1–86400). Use a noninteractive command: pipes (including MCP stdio) and
files pass through, but the job cannot read from your terminal. Arguments
are passed literally. For example, an MCP client can launch
`fleet-agent run --grant-cpu 600 -- fleet-agent serve --resources`. This requires
a systemd user session and writable cgroup v2 CPU control. It is not a sandbox.
Run only programs you trust. Only one CPU grant can be active per state root.

In **Processes** or **Local activity → CPU**, check the job name and PID.
Adjust its proposed cap with − / + or Ctrl-Left / Right (add Shift for 10-point
steps). Apply with Ctrl-Enter. The job and its children share 1–100% of one
core, subject to the kernel's minimum quota. The first proposal is 20%.
**Restore** (Ctrl-Backspace) removes the cap; 100% still limits a multi-core
job to one core. If the supervising CLI dies, a separate
guardian restores the budget; the job still has its deadline. Fleet cannot
attach to an existing PID, change the GPU policy of an agent, or launch a
command through MCP. The diagnostic commands `fleet-agent benchmark cpu 30`
and `fleet-agent benchmark gpu 30` remain available. Only the hardware GLES 3
test renderer grants frame-rate control.

For non-sensitive output, put `--cache-output` before `--`. After a successful
run, Fleet saves nonempty stdout (up to 8 MiB) as a private gzip archive and
an expanded copy. **Agent output** (`fleet-agent inspect agent-cache`) can
remove or rebuild that copy. Remove it before saving another run. Older
archives stay on disk; only the latest is offered for rebuild. Fleet never
removes the job's own files or accepts a cache path.

`fleet-agent capture` saves a private process snapshot (including process
names) and expanded working copy. Removing the copy keeps its compressed
original. Rebuilding is available until the next capture.

For the same controls over MCP, connect to `fleet-agent serve --resources`.
Only `fleet_inspect`, `fleet_resolve` and `fleet_result` are exposed. Start
with `{"resource":"storage"}`. The equivalent CLI is `fleet-agent inspect
storage`. To approve, pass its exact `preview` object with `confirm` set to
`true` to `fleet_resolve` or `fleet-agent resolve '<JSON>'`. Reuse that
request ID on retries. Read `fleet-agent result ID` or call `fleet_result`
with `{"requestId":"ID"}`. Only `verified` confirms the effect. If interrupted
with a pending receipt, inspect again rather than assuming success.
Keep both Linux executables side by side and use the same state root.

`fleet-agent inspect cpu 37` or `fleet_inspect` with
`{"resource":"cpu","cpuPercent":37}` previews a 37% cap. The top-level
`cpuPercent` is the current cap, not measured use. Zero means original policy;
an absent field means no grant. Preview 0 to restore. A `limitCpu` request
requires the explicit `cpuPercent` from the preview.

### Local Open Sound Control

`fleet-agent serve --osc` prints its private Unix stream socket path on stderr.
Use one OSC 1.0 message per connection, with a four-byte big-endian length
(maximum 4096 bytes). Replies use the same framing, `/fleet/reply ,s` with a
JSON string containing the result or `error`. No UDP or remote listener.

- `/fleet/cpu/inspect ,` reads the current job. Supply `,i` with 1–100 or
  0 to preview a specific cap or restore.
- `/fleet/cpu/set ,sssiT` takes the preview's `target`, `expectedRevision`,
  `requestId`, the requested integer level, and explicit OSC true (no payload
  for `T`). Only send after approval. Keep the same ID and level on retries.
- `/fleet/result ,s` reads a receipt by ID. Only `verified` confirms the change.
  Inspect again before adjusting further; a stale revision cannot change a job.

Build:

- macOS: `scripts/build-macos-app.sh` (builds and assembles the .app).
- Linux: `cargo build --locked --release -p fleet-console -p fleet-agent --bins` in `rust/`, then run
  `target/release/FleetConsole` inside the desktop session.

Run `Scripts/verify-rust-clients.sh` from the repository root for the
FleetConsole binary tests, controller protocol tests, and source identity check.
