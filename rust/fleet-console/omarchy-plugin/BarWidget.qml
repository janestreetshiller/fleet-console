import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Commons as Commons
import qs.Ui

// The FleetConsole bar widget. All numbers come from the GPUI FleetConsole
// tray app, which writes one small JSON document (bar-status.json, 0600,
// atomic) under the fleet state directory every time its sampler ticks.
// This widget only reads that file; it runs no probes of its own.
BarWidget {
  id: root
  moduleName: "fleetconsole.bar"

  readonly property string home: Quickshell.env("HOME") || ""
  readonly property string stateDir: (Quickshell.env("XDG_STATE_HOME") || home + "/.local/state") + "/fleetconsole"
  readonly property string statusPath: stateDir + "/bar-status.json"

  // The status document, or null before the first sample.
  property var status: null

  // Awaiting replies turns the widget to the urgent color.
  readonly property bool needsAttention: !!status && status.awaiting > 0
  readonly property bool offline: !!status && status.connected === false

  readonly property string label: {
    if (!status) return "\uF4BC"
    var cpu = status.cpu
    var ram = status.ram
    var text = ""
    if (cpu !== null && cpu !== undefined) text += "\uF4BC " + cpu + "%"
    if (ram !== null && ram !== undefined) text += "  \uF437 " + ram + "%"
    return text === "" ? "\uF4BC" : text
  }

  readonly property string tip: {
    if (!status) return strings.t("waiting")
    var parts = []
    parts.push(status.connected
      ? strings.t("connected")
      : strings.t("offline"))
    if (status.devices > 0) {
      parts.push(strings.tn("devices", status.devices)
        .arg(Commons.I18n.formatNumber(status.devices))
        .arg(Commons.I18n.formatNumber(status.reachable)))
    }
    if (status.awaiting > 0) {
      parts.push(strings.tn("awaiting", status.awaiting)
        .arg(Commons.I18n.formatNumber(status.awaiting)))
    }
    if (status.disk !== null && status.disk !== undefined) {
      parts.push(Commons.I18n.formatNumber(status.disk) + "% " + strings.t("disk"))
    }
    return parts.join(" · ")
  }

  Commons.Translations {
    id: strings
    directory: Qt.resolvedUrl("i18n")
  }

  FileView {
    id: statusFile
    path: root.statusPath
    watchChanges: true
    printErrors: false
    onFileChanged: reload()
    onLoaded: root.parse(text())
    onLoadFailed: root.status = null
  }

  // The file watcher is primary; this slow timer only re-checks while the
  // tray app samples at its slow (dashboard-closed) cadence.
  Timer {
    interval: 6000
    repeat: true
    running: true
    onTriggered: statusFile.reload()
  }

  // Added from the marketplace without the app: open the setup prompt once,
  // from one monitor's widget. Installed, already prompting, or declined
  // before means nothing happens.
  Timer {
    interval: 3000
    running: true
    onTriggered: {
      var widgets = root.bar ? root.bar.moduleWidgets(root.moduleName) : []
      if (widgets.length > 0 && widgets[0] !== root) return
      var dir = decodeURIComponent(String(Qt.resolvedUrl(".")).replace(/^file:\/\//, "")).replace(/\/$/, "")
      Quickshell.execDetached(["bash", "-c",
        "systemctl --user cat fleet-console.service >/dev/null 2>&1 && exit 0; " +
        "[ -e \"${XDG_STATE_HOME:-$HOME/.local/state}/fleetconsole/setup-declined\" ] && exit 0; " +
        "[ -f \"$1/install.sh\" ] || exit 0; " +
        "pgrep -f -- '[i]nstall[.]sh --ask' >/dev/null && exit 0; " +
        "exec omarchy-launch-floating-terminal-with-presentation \"$(printf 'bash %q --ask' \"$1/install.sh\")\"",
        "fleetconsole-setup", dir])
    }
  }

  function parse(content) {
    try {
      var parsed = JSON.parse(String(content || ""))
      root.status = parsed && typeof parsed === "object" ? parsed : null
    } catch (e) {
      console.warn("fleet", "Ignoring bad bar-status.json:", e)
      root.status = null
    }
  }

  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight
  visible: status !== null

  WidgetButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    text: root.label
    fontSize: Style.font.caption
    tooltipText: root.tip
    active: root.needsAttention
    opacity: root.offline ? 0.62 : 1.0

    onPressed: function(mouseButton) {
      if (mouseButton === Qt.LeftButton) {
        // Safe to run when the app is already resident: the second launch
        // hands the dashboard request to the running instance and exits.
        root.bar.run("sh -c 'command -v FleetConsole >/dev/null 2>&1 && FleetConsole --dashboard=overview || omarchy-notification-send \"FleetConsole\" \"Not installed on PATH\"'")
      } else if (mouseButton === Qt.RightButton) {
        root.bar.run("sh -c 'command -v FleetConsole >/dev/null 2>&1 && FleetConsole --popover || true'")
      }
    }
  }
}
