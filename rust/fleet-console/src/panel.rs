mod auth;
mod metrics;
mod registry;

use crate::{
    config_warning, controller, open_dashboard,
    quickview::{fmt_bytes, fmt_rate, quick_view},
    Module, Shell,
};
use auth::Method;
use gpui::{
    div, prelude::*, px, rgb, Context, Div, FocusHandle, KeyDownEvent, SharedString, Window,
};
pub use metrics::{DiskIo, LinuxStats, TrayReadings};
pub use registry::scope_uuid;
use registry::{Change, Kind, Process, Registry};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use uuid::Uuid;

const LEASE: Duration = Duration::from_secs(60);
const MUTED: u32 = 0xb0b2b8;
const LINE: u32 = 0x393a3e;
const ACTIVE: u32 = 0xefe7d8;

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Stats,
    Cluster,
    Map,
    Lock,
}
const TABS: [(Tab, &str); 4] = [
    (Tab::Stats, "Stats"),
    (Tab::Cluster, "Cluster"),
    (Tab::Map, "UUID Map"),
    (Tab::Lock, "Lock"),
];

enum Gate {
    Locked,
    Pending(Instant),
    Open { until: Instant, registry: Registry },
}

impl Gate {
    fn registry(&self) -> Option<&Registry> {
        match self {
            Self::Open { until, registry } if Instant::now() < *until => Some(registry),
            _ => None,
        }
    }

    fn complete(&mut self, ticket: Instant, registry: Option<Registry>) {
        if !matches!(self, Self::Pending(t) if *t == ticket) {
            return;
        }
        *self = match registry {
            Some(registry) if ticket.elapsed() < LEASE => Self::Open {
                registry,
                until: Instant::now() + LEASE,
            },
            _ => Self::Locked,
        };
    }
}

pub struct PopoverView {
    focus: FocusHandle,
    tab: Tab,
    gate: Gate,
    path: PathBuf,
    source: Option<Uuid>,
    kind: usize,
    editing: Option<(Process, Option<Uuid>, String)>,
    notice: &'static str,
    refreshing: bool,
}

fn row() -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.))
}
fn column() -> Div {
    div().flex().flex_col().gap(px(8.)).flex_shrink_0()
}
fn hint(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(12.))
        .text_color(rgb(MUTED))
        .child(text.into())
}
fn line(label: &str, value: String) -> Div {
    row()
        .border_t_1()
        .border_color(rgb(LINE))
        .pt(px(8.))
        .child(hint(label.to_owned()))
        .child(value)
}

fn button(
    cx: &Context<PopoverView>,
    id: impl Into<SharedString>,
    label: &'static str,
    selected: bool,
    action: impl Fn(&mut PopoverView, &mut Window, &mut Context<PopoverView>) + 'static,
) -> impl IntoElement {
    div()
        .id(id.into())
        .focusable()
        .tab_index(0)
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .h(px(36.))
        .px(px(12.))
        .rounded(px(7.))
        .border_1()
        .border_color(rgb(if selected { ACTIVE } else { LINE }))
        .bg(rgb(if selected { ACTIVE } else { 0x26272a }))
        .text_color(rgb(if selected { 0x26221d } else { 0xf0eee9 }))
        .hover(|s| s.border_color(rgb(MUTED)))
        .focus(|s| s.border_color(rgb(0x83c5ff)))
        .child(label)
        .on_click(cx.listener(move |this, _, window, cx| {
            action(this, window, cx);
            cx.notify();
        }))
}

impl PopoverView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window);
        cx.observe_window_activation(window, |this, window, cx| {
            // The desktop prompt can temporarily own focus while a challenge is pending.
            if !window.is_window_active() && matches!(this.gate, Gate::Open { .. }) {
                this.lock();
                cx.notify();
            }
        })
        .detach();
        Self {
            focus,
            tab: Tab::Stats,
            gate: Gate::Locked,
            path: cx
                .global::<Shell>()
                .config_path
                .file()
                .with_file_name("process-tags.json"),
            source: None,
            kind: 0,
            editing: None,
            notice: "",
            refreshing: false,
        }
    }

    fn lock(&mut self) {
        self.gate = Gate::Locked;
        self.source = None;
        self.editing = None;
        self.notice = "";
    }

    fn select(&mut self, tab: Tab) {
        if matches!(self.gate, Gate::Pending(_)) || matches!(tab, Tab::Stats | Tab::Cluster) {
            self.lock();
        }
        self.editing = None;
        self.tab = tab;
        self.notice = "";
    }

    pub fn needs_processes(&self) -> bool {
        self.tab == Tab::Map && self.gate.registry().is_some()
    }

    pub fn tick(&mut self, cx: &mut Context<Self>) {
        if matches!(self.gate, Gate::Open { .. }) && self.gate.registry().is_none()
            || matches!(self.gate, Gate::Pending(t) if t.elapsed() >= LEASE)
        {
            self.lock();
            self.notice = "Verification expired.";
            cx.notify();
        } else if self.tab != Tab::Lock {
            cx.notify();
        }
    }

    fn verify(&mut self, method: Method, window: &Window, cx: &mut Context<Self>) {
        if !matches!(self.gate, Gate::Locked) {
            return;
        }
        let ticket = Instant::now();
        self.gate = Gate::Pending(ticket);
        self.notice = "";
        let path = self.path.clone();
        let result = cx.background_executor().spawn(async move {
            if !auth::verify(method) {
                return Err("Verification cancelled, refused or unavailable.");
            }
            Registry::load(&path)
                .map_err(|_| "Cannot open the private registry. Check its format and permissions.")
        });
        cx.spawn_in(window, async move |entity, cx| {
            let result = result.await;
            let _ = entity.update_in(cx, |this, window, cx| {
                if !matches!(this.gate, Gate::Pending(t) if t == ticket) {
                    return;
                }
                if !window.is_window_active() {
                    this.lock();
                    cx.notify();
                    return;
                }
                this.notice = result.as_ref().err().copied().unwrap_or("");
                this.gate.complete(ticket, result.ok());
                if this.gate.registry().is_some() {
                    this.tab = Tab::Map;
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn change(&mut self, change: Change) {
        let Gate::Open { until, registry } = &mut self.gate else {
            return;
        };
        if Instant::now() >= *until {
            self.lock();
            return;
        }
        if registry.update(&self.path, change).is_err() {
            self.notice =
                "Not saved. Check for duplicate links or reopen the map to reload changes.";
            return;
        }
        self.notice = "Saved locally.";
        self.source = None;
        self.editing = None;
    }

    fn keys(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        if key.modifiers.control || key.modifiers.platform || key.modifiers.alt {
            return;
        }
        if self.gate.registry().is_some() && self.editing.is_some() {
            match key.key.as_str() {
                "escape" => self.editing = None,
                "enter" => self.save_tag(),
                _ => {
                    let text = &mut self.editing.as_mut().unwrap().2;
                    if key.key == "backspace" {
                        text.pop();
                    } else if let Some(s) = &key.key_char {
                        text.extend(
                            s.chars()
                                .filter(|c| !c.is_control())
                                .take(40usize.saturating_sub(text.chars().count())),
                        );
                    }
                }
            }
        } else {
            match key.key.as_str() {
                "escape" => {
                    self.lock();
                    window.remove_window();
                }
                "tab" if key.modifiers.shift => window.focus_prev(),
                "tab" => window.focus_next(),
                "l" => {
                    self.lock();
                    self.tab = Tab::Lock;
                }
                "1" | "2" | "3" | "4" => {
                    self.select(TABS[(key.key.as_bytes()[0] - b'1') as usize].0)
                }
                _ => return,
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn save_tag(&mut self) {
        if let Some((process, scope, label)) = self.editing.take() {
            let label = if label.trim().is_empty() {
                process.name.clone()
            } else {
                label
            };
            self.change(Change::Tag(process, scope, label));
        }
    }

    fn stats(&self, shell: &Shell) -> Div {
        let mut body = column().child(quick_view(shell.sample.as_ref()));
        if let Some(s) = &shell.sample {
            body = body
                .child(line("Processor", s.cpu_help.clone()))
                .child(line("Graphics", s.linux.graphics()))
                .child(line(
                    "Storage I/O",
                    format!(
                        "{} read  ·  {} write",
                        fmt_rate(s.linux.read),
                        fmt_rate(s.linux.write)
                    ),
                ))
                .child(line(
                    "Memory",
                    format!(
                        "{} used of {}",
                        fmt_bytes(s.mem_used_bytes),
                        fmt_bytes(s.mem_total_bytes)
                    ),
                ));
        }
        body
    }

    fn cluster(&self, shell: &Shell, cx: &Context<Self>) -> Div {
        let mut body = column().child(row().child("Device readings").child(button(
            cx,
            "refresh",
            if self.refreshing {
                "Refreshing…"
            } else {
                "Refresh"
            },
            false,
            |this, _, cx| {
                if this.refreshing {
                    return;
                }
                this.refreshing = true;
                let response = cx.background_executor().spawn(async {
                    controller::send_one_shot(&fleet_proto::RpcRequest::new(
                        fleet_proto::RpcOp::RefreshDevices,
                    ))
                    .is_ok()
                });
                cx.spawn(async move |entity, cx| {
                    let ok = response.await;
                    let _ = entity.update(cx, |this, cx| {
                        this.refreshing = false;
                        if this.tab == Tab::Cluster {
                            this.notice = if ok {
                                "Refresh requested from fleetd."
                            } else {
                                "Controller unavailable."
                            };
                        }
                        cx.notify();
                    });
                })
                .detach();
            },
        )));
        if let Some(s) = &shell.sample {
            body = body.child(line("This computer", s.meters.text()));
        }
        let Some(snapshot) = shell.snapshot.as_ref() else {
            return body.child(hint("Waiting for a device snapshot from fleetd."));
        };
        if !shell.connected {
            body = body.child(hint("Controller offline. Showing last reported devices."));
        }
        for device in &snapshot.devices {
            let evidence = &device["evidence"];
            if evidence["isSelf"] == true {
                continue;
            }
            let state = if evidence["tcpOK"] == true || evidence["icmpOK"] == true {
                "Reachable"
            } else if evidence["tcpOK"] == false && evidence["icmpOK"] == false {
                "Unreachable"
            } else if evidence["tailscaleOnline"] == true {
                "On tailnet"
            } else {
                "Unknown"
            };
            let metrics = &device["metrics"];
            let mut values = Vec::new();
            for (key, label) in [("cpuPct", "CPU"), ("gpuPct", "GPU")] {
                if let Some(n) = metrics[key].as_f64() {
                    values.push(format!("{label} {n:.0}%"));
                }
            }
            for (key, label) in [("memUsedGB", "RAM"), ("diskUsedGB", "Disk")] {
                if let Some(n) = metrics[key].as_f64() {
                    values.push(format!("{label} {n:.1} GB"));
                }
            }
            body = body.child(
                column()
                    .child(line(
                        device["name"].as_str().unwrap_or("Device"),
                        state.into(),
                    ))
                    .child(hint(if values.is_empty() {
                        "No metrics reported".into()
                    } else {
                        values.join("  ·  ")
                    })),
            );
        }
        body
    }

    fn lock_view(&self, cx: &Context<Self>) -> Div {
        let body = column().pt(px(22.)).gap(px(15.));
        if self.gate.registry().is_some() {
            return body
                .child("UUID Map unlocked")
                .child(hint(
                    "Locks on focus loss, leaving the map or after one minute.",
                ))
                .child(button(cx, "lock", "Lock now", true, |this, _, _| {
                    this.lock()
                }));
        }
        let body = body
            .child(div().text_size(px(19.)).child("UUID Map locked"))
            .child(hint(
                "Verify locally to view process tags and edit relationships.",
            ));
        if matches!(self.gate, Gate::Pending(_)) {
            body.child("Waiting for local verification…").child(button(
                cx,
                "cancel",
                "Cancel",
                false,
                |this, _, _| this.lock(),
            ))
        } else {
            body.child(
                row()
                    .child(button(cx, "touch", "Fingerprint", true, |this, w, cx| {
                        this.verify(Method::Fingerprint, w, cx)
                    }))
                    .child(button(
                        cx,
                        "desktop",
                        "Verify with desktop",
                        false,
                        |this, w, cx| this.verify(Method::Desktop, w, cx),
                    )),
            )
            .child(hint(
                "Use your system PIN if offered by the desktop. FleetConsole never asks for it.",
            ))
        }
    }

    fn process(&self, process: Process, scope: Option<Uuid>, cx: &Context<Self>) -> Div {
        let id = format!("tag-{}-{}-{}", process.device, process.pid, process.started);
        let title = format!(
            "{}  ·  {}  ·  {}",
            process.device, process.pid, process.name
        );
        row().child(hint(title)).child(button(
            cx,
            id,
            if scope.is_some() {
                "Tag scope"
            } else {
                "Tag UUID"
            },
            false,
            move |this, window, _| {
                if this.gate.registry().is_some() {
                    this.editing = Some((process.clone(), scope, String::new()));
                    this.focus.focus(window);
                }
            },
        ))
    }

    fn map(&self, registry: &Registry, shell: &Shell, cx: &Context<Self>) -> Div {
        if let Some((process, _, draft)) = &self.editing {
            return column()
                .child(format!(
                    "Tag {} · {} · {}",
                    process.device, process.pid, process.name
                ))
                .child(hint(
                    "Type a label or leave it blank to use the process name.",
                ))
                .child(
                    div()
                        .p(px(10.))
                        .border_1()
                        .border_color(rgb(ACTIVE))
                        .child(format!("{draft}│")),
                )
                .child(
                    row()
                        .child(button(cx, "cancel-tag", "Cancel", false, |this, _, _| {
                            this.editing = None
                        }))
                        .child(button(cx, "save-tag", "Save tag", true, |this, _, _| {
                            this.save_tag()
                        })),
                );
        }
        let mut body = column().child(
            row()
                .child(format!(
                    "{} tags · {} links",
                    registry.tags.len(),
                    registry.relations.len()
                ))
                .child(button(cx, "lock-map", "Lock now", false, |this, _, _| {
                    this.lock()
                })),
        );
        if let Some(source) = self.source.and_then(|id| registry.tag(id)) {
            body = body.child(
                row()
                    .child(format!("{} → choose target", source.label))
                    .child(button(
                        cx,
                        "kind",
                        Kind::ALL[self.kind].label(),
                        true,
                        |this, _, _| this.kind = (this.kind + 1) % Kind::ALL.len(),
                    ))
                    .child(button(cx, "cancel-link", "Cancel", false, |this, _, _| {
                        this.source = None
                    })),
            );
        }
        for tag in &registry.tags {
            let id = tag.uuid;
            let mut entry = row().child(
                column()
                    .child(format!(
                        "{} · {} · {}",
                        tag.label, tag.process.device, tag.process.pid
                    ))
                    .child(hint(id.to_string())),
            );
            if let Some(source) = self.source {
                if source != id {
                    entry = entry.child(button(
                        cx,
                        format!("target-{id}"),
                        "Link here",
                        false,
                        move |this, _, _| {
                            this.change(Change::Link(source, Kind::ALL[this.kind], id))
                        },
                    ));
                }
            } else {
                entry = entry
                    .child(button(
                        cx,
                        format!("from-{id}"),
                        "Link",
                        false,
                        move |this, _, _| this.source = Some(id),
                    ))
                    .child(button(
                        cx,
                        format!("remove-{id}"),
                        "Untag",
                        false,
                        move |this, _, _| this.change(Change::Untag(id)),
                    ));
            }
            body = body.child(entry);
        }
        for relation in &registry.relations {
            let (Some(from), Some(to)) = (
                registry.tag(relation.from_uuid),
                registry.tag(relation.to_uuid),
            ) else {
                continue;
            };
            let id = relation.id.clone();
            body = body.child(
                row()
                    .child(format!(
                        "{}:{} {} {}:{}",
                        from.process.device,
                        from.label,
                        relation.kind.label(),
                        to.process.device,
                        to.label
                    ))
                    .child(button(
                        cx,
                        format!("unlink-{id}"),
                        "Unlink",
                        false,
                        move |this, _, _| this.change(Change::Unlink(id.clone())),
                    )),
            );
        }
        body = body.child(hint("Processes · local and reported remote services"));
        if shell.processes.is_empty() {
            body = body.child(hint("Waiting for process sample…"));
        }
        for p in shell.processes.iter().take(12) {
            body = body.child(self.process(
                Process {
                    device: "self".into(),
                    pid: p.pid,
                    started: p.started,
                    name: p.name.clone(),
                },
                p.scope,
                cx,
            ));
        }
        if let Some(snapshot) = shell.snapshot.as_ref().filter(|_| shell.connected) {
            for device in &snapshot.devices {
                let Some(id) = device["id"]
                    .as_str()
                    .filter(|id| *id != "self" && !id.is_empty())
                else {
                    continue;
                };
                if device["evidence"]["isSelf"] == true {
                    continue;
                }
                let Some(services) = device["remoteServices"].as_array() else {
                    continue;
                };
                for service in services {
                    let Some(pid) = service["pid"]
                        .as_u64()
                        .and_then(|p| u32::try_from(p).ok())
                        .filter(|p| *p > 0)
                    else {
                        continue;
                    };
                    let Some(started) = service["startedAt"].as_f64().filter(|t| *t > 0.) else {
                        continue;
                    };
                    let name = service["friendlyName"].as_str().unwrap_or("Service");
                    body = body.child(self.process(
                        Process {
                            device: id.into(),
                            pid,
                            started: started as u64,
                            name: name.into(),
                        },
                        None,
                        cx,
                    ));
                }
            }
        }
        body
    }
}

impl Render for PopoverView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let shell = cx.global::<Shell>();
        let content = match self.tab {
            Tab::Stats => self.stats(shell),
            Tab::Cluster => self.cluster(shell, cx),
            Tab::Map => match self.gate.registry() {
                Some(registry) => self.map(registry, shell, cx),
                None => self.lock_view(cx),
            },
            Tab::Lock => self.lock_view(cx),
        };
        div()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::keys))
            .size_full()
            .flex()
            .flex_col()
            .p(px(16.))
            .gap(px(12.))
            .bg(rgb(0x1b1b1d))
            .text_color(rgb(0xf0eee9))
            .text_size(px(13.))
            .child(
                row()
                    .child(
                        column()
                            .gap(px(2.))
                            .child(div().text_size(px(17.)).child("FleetConsole"))
                            .child(hint(shell.status_line())),
                    )
                    .child(
                        row()
                            .child(button(cx, "dashboard", "Dashboard", false, |_, _, cx| {
                                open_dashboard(cx, Module::Overview)
                            }))
                            .child(button(cx, "quit", "Quit", false, |_, _, cx| cx.quit())),
                    ),
            )
            .child(
                row().children(TABS.into_iter().enumerate().map(|(i, (tab, label))| {
                    div().flex_1().child(button(
                        cx,
                        format!("tab-{i}"),
                        label,
                        self.tab == tab,
                        move |this, _, _| this.select(tab),
                    ))
                })),
            )
            .children(config_warning(cx))
            .when(!self.notice.is_empty(), |d| d.child(hint(self.notice)))
            .child(
                div()
                    .id(("panel", self.tab as usize))
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .child(content),
            )
            .child(
                row()
                    .child(hint("1–4  Tabs     L  Lock     Esc  Close"))
                    .child(hint(if self.gate.registry().is_some() {
                        "Map unlocked"
                    } else {
                        "Map locked"
                    })),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancelled_failed_and_expired_challenges_do_not_unlock() {
        let temp = tempfile::tempdir().unwrap();
        let store = || Registry::load(&temp.path().join("tags")).unwrap();
        let ticket = Instant::now();
        let mut gate = Gate::Locked;
        gate.complete(ticket, Some(store()));
        assert!(gate.registry().is_none());
        gate = Gate::Pending(ticket);
        gate.complete(ticket, None);
        assert!(gate.registry().is_none());
        let old = ticket - LEASE;
        gate = Gate::Pending(old);
        gate.complete(old, Some(store()));
        assert!(gate.registry().is_none());
        gate = Gate::Pending(ticket);
        gate.complete(ticket, Some(store()));
        assert!(gate.registry().is_some());
        gate = Gate::Open {
            until: ticket,
            registry: store(),
        };
        assert!(gate.registry().is_none());
    }
}
