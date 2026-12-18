use crate::{
    dashboard::{now_seconds, DashboardView, Module},
    peers::{self, Device},
    quickview::fmt_bytes,
    sampler::{value_text, Meters, ProcRow},
    Shell,
};
use gpui::{
    div, prelude::*, px, relative, rgb, uniform_list, Context, FontWeight, KeyDownEvent,
    ScrollStrategy, UniformListScrollHandle, Window,
};
use std::{
    collections::HashMap,
    rc::Rc,
    time::{Duration, Instant},
};

const PEER_INTERVAL: Duration = Duration::from_secs(5);
const BUSY: usize = 5;

#[derive(Default)]
pub(crate) struct Menu {
    previous: Option<Module>,
    generation: u64,
    sampled: Option<Instant>,
    local: Option<Vec<ProcRow>>,
    peers: Vec<Device>,
    device: Option<String>,
    inspect: Option<Identity>,
    rows: Rc<Vec<Row>>,
    cursor: usize,
    scroll: UniformListScrollHandle,
}

#[derive(Clone, PartialEq, Eq)]
struct Identity {
    pid: u32,
    started: Option<u64>,
    name: String,
}

struct Row {
    id: Identity,
    parent: String,
    agent: String,
    cpu: f32,
    memory: u64,
}

struct Reading<'a> {
    pid: u32,
    started: Option<u64>,
    name: &'a str,
    parent: Option<u32>,
    agent: Option<&'a str>,
    cpu: f32,
    memory: u64,
}

impl Reading<'_> {
    fn matches(&self, id: &Identity) -> bool {
        self.pid == id.pid && self.started == id.started && self.name == id.name
    }
}

// Exact process names only. An interpreter isn't an agent unless the local
// controller also observed its PID and start time. Never inspect arguments.
fn agent_executable(name: &str) -> Option<&str> {
    match name {
        "omp" | "codex" | "claude" | "gemini" | "opencode" | "aider" | "grok" | "qwen"
        | "hermes" | "fleet-agent" => Some(name),
        _ => None,
    }
}

// A projection always belongs to one device and one sample. Follow observed
// parent edges outward from agents, never across a missing or reused parent.
fn project(mut readings: Vec<Reading<'_>>, inspect: Option<&Identity>) -> Vec<Row> {
    // The sampler already delivers local rows in this order; peers need not.
    readings.sort_unstable_by(|a, b| b.cpu.total_cmp(&a.cpu).then(a.pid.cmp(&b.pid)));
    let mut by_pid = HashMap::with_capacity(readings.len());
    for (i, p) in readings.iter().enumerate() {
        by_pid
            .entry(p.pid)
            .and_modify(|entry| *entry = None)
            .or_insert(Some(i));
    }
    let lookup = |pid: u32| by_pid.get(&pid).copied().flatten();
    let mut parents: Vec<_> = readings
        .iter()
        .map(|p| {
            p.parent
                .and_then(lookup)
                .filter(|&j| readings[j].started <= p.started)
        })
        .collect();
    // Resolve each chain once. A cyclic sample has no trustworthy edges in
    // the cycle, even if one member has an independently identified agent.
    let mut roots: Vec<_> = readings
        .iter()
        .enumerate()
        .map(|(i, p)| p.agent.map(|name| (i, name)))
        .collect();
    let mut done = vec![false; readings.len()];
    let mut path = Vec::new();
    for i in 0..readings.len() {
        let mut current = Some(i);
        while let Some(j) = current {
            if done[j] {
                if let Some(start) = path.iter().position(|&index| index == j) {
                    for &index in &path[start..] {
                        parents[index] = None;
                    }
                }
                break;
            }
            done[j] = true;
            path.push(j);
            current = parents[j];
        }
        while let Some(j) = path.pop() {
            if roots[j].is_none() {
                roots[j] = parents[j].and_then(|parent| roots[parent]);
            }
        }
    }
    let indices: Vec<_> = if let Some(id) = inspect {
        let Some(i) = lookup(id.pid).filter(|&i| readings[i].matches(id)) else {
            return Vec::new();
        };
        let mut family = vec![i];
        family.extend(parents[i]);
        family.extend(parents.iter().enumerate().filter_map(|(j, parent)| {
            (*parent == Some(i) && lookup(readings[j].pid).is_some()).then_some(j)
        }));
        family
    } else {
        readings
            .iter()
            .enumerate()
            .filter(|(_, p)| lookup(p.pid).is_some())
            .enumerate()
            .filter_map(|(rank, (i, _))| (rank < BUSY || roots[i].is_some()).then_some(i))
            .collect()
    };
    indices
        .into_iter()
        .map(|i| {
            let p = &readings[i];
            let parent = parents[i].map(|j| &readings[j]);
            Row {
                id: Identity {
                    pid: p.pid,
                    started: p.started,
                    name: p.name.to_owned(),
                },
                parent: match (parent, p.parent) {
                    (Some(parent), _) => format!("{} · {}", parent.name, parent.pid),
                    (None, Some(pid)) if pid > 0 && !by_pid.contains_key(&pid) => {
                        format!("PID {pid}")
                    }
                    _ => "—".into(),
                },
                agent: match roots[i] {
                    Some((root, name)) if root != i && p.started.is_some() => {
                        format!("{} · {}", name, readings[root].pid)
                    }
                    Some((_, name)) if p.started.is_some() && name == p.name => {
                        "This process".into()
                    }
                    Some((_, name)) => name.to_owned(),
                    None => "—".into(),
                },
                cpu: p.cpu,
                memory: p.memory,
            }
        })
        .collect()
}

impl Menu {
    pub(crate) fn pause(&mut self) {
        self.generation += 1;
        self.sampled = None;
    }

    fn choose(&mut self, device: Option<String>) {
        self.device = device;
        self.inspect = None;
        self.cursor = 0;
        self.rows = Rc::default();
        self.scroll = UniformListScrollHandle::new();
    }

    fn replace_peers(&mut self, devices: Vec<Device>) {
        self.peers = devices;
        if self.device.is_some() && self.selected_device().is_none() {
            self.choose(None);
        }
    }

    fn selected_device(&self) -> Option<&Device> {
        let name = self.device.as_deref()?;
        self.peers.iter().find(|d| d.name == name)
    }

    fn move_cursor(&mut self, index: usize) {
        self.cursor = index;
        self.scroll.scroll_to_item(index, ScrollStrategy::Center);
    }
}

impl DashboardView {
    pub(crate) fn navigate(&mut self, module: Module) {
        if self.module == module {
            return;
        }
        if module == Module::Meters {
            self.meter.previous = Some(self.module);
        } else if self.module == Module::Meters {
            self.meter = Menu {
                generation: self.meter.generation + 1,
                ..Menu::default()
            };
        }
        self.module = module;
        self.scroll.set_offset(Default::default());
    }

    fn toggle_meter(&mut self) {
        self.navigate(if self.module == Module::Meters {
            self.meter.previous.unwrap_or(Module::Overview)
        } else {
            Module::Meters
        });
    }

    pub(crate) fn refresh_peers(&mut self, cx: &mut Context<Self>) {
        if self.module != Module::Meters
            || !self.activity.active
            || self
                .meter
                .sampled
                .is_some_and(|at| at.elapsed() < PEER_INTERVAL)
            || cx.global::<Shell>().peer_read_pending
        {
            return;
        }
        // The gate outlives this dashboard. Closing and reopening the window
        // while the bounded read is running must not start a second one.
        cx.global_mut::<Shell>().peer_read_pending = true;
        let generation = self.meter.generation;
        let work = cx.background_spawn(async { peers::read() });
        cx.spawn(async move |this, cx| {
            let devices = work.await;
            let _ = cx.update(|cx| cx.global_mut::<Shell>().peer_read_pending = false);
            let _ = this.update(cx, |v, cx| {
                if v.module != Module::Meters
                    || !v.activity.active
                    || v.meter.generation != generation
                {
                    return;
                }
                v.meter.sampled = Some(Instant::now());
                let viewing_peer = v.meter.device.is_some();
                v.meter.replace_peers(devices);
                if viewing_peer {
                    v.rebuild_meter();
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn update_meter_processes(&mut self, rows: Vec<ProcRow>, cx: &mut Context<Self>) {
        if self.module == Module::Meters && self.activity.active {
            self.meter.local = Some(rows);
            if self.meter.device.is_none() {
                self.rebuild_meter();
                cx.notify();
            }
        }
    }

    fn rebuild_meter(&mut self) {
        let menu = &mut self.meter;
        let rows = if menu.device.is_some() {
            let Some(peer) = menu.selected_device() else {
                menu.rows = Rc::default();
                menu.cursor = 0;
                return;
            };
            project(
                peer.processes
                    .iter()
                    .map(|p| Reading {
                        pid: p.pid,
                        started: Some(p.started),
                        name: &p.name,
                        parent: p.parent,
                        agent: agent_executable(&p.name),
                        cpu: p.cpu,
                        memory: p.memory,
                    })
                    .collect(),
                menu.inspect.as_ref(),
            )
        } else {
            let now = now_seconds();
            let tools: HashMap<_, _> = self
                .snapshot
                .iter()
                .filter(|_| self.connected)
                .flat_map(|s| s.agent_tools(now))
                .collect();
            project(
                menu.local
                    .iter()
                    .flatten()
                    .map(|p| Reading {
                        pid: p.pid,
                        started: Some(p.started),
                        name: &p.name,
                        parent: p.parent,
                        agent: tools
                            .get(&(p.pid, p.started))
                            .copied()
                            .or_else(|| agent_executable(&p.name)),
                        cpu: p.cpu_pct,
                        memory: p.mem_bytes,
                    })
                    .collect(),
                menu.inspect.as_ref(),
            )
        };
        let previous = menu.rows.get(menu.cursor).map(|r| &r.id);
        let cursor = previous
            .and_then(|id| rows.iter().position(|r| &r.id == id))
            .unwrap_or(0);
        if cursor != menu.cursor {
            menu.move_cursor(cursor);
        }
        menu.rows = Rc::new(rows);
    }

    fn inspect_process(&mut self, id: Option<Identity>) {
        let previous = std::mem::replace(&mut self.meter.inspect, id);
        self.meter.cursor = 0;
        self.meter.rows = Rc::default();
        self.meter.scroll = UniformListScrollHandle::new();
        self.rebuild_meter();
        if self.meter.inspect.is_none() {
            if let Some(index) = self
                .meter
                .rows
                .iter()
                .position(|r| Some(&r.id) == previous.as_ref())
            {
                self.meter.move_cursor(index);
            }
        }
    }

    pub(crate) fn meter_keys(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.module != Module::Meters || event.keystroke.modifiers.modified() {
            return;
        }
        let menu = &mut self.meter;
        let key = event.keystroke.key.as_str();
        let count = menu.rows.len();
        match key {
            "up" | "down" if count > 0 => {
                let delta = if key == "up" { count - 1 } else { 1 };
                menu.move_cursor((menu.cursor + delta) % count);
            }
            "left" | "right" | "tab" if !menu.peers.is_empty() => {
                let n = menu.peers.len() + 1;
                let current = menu
                    .peers
                    .iter()
                    .position(|p| Some(&p.name) == menu.device.as_ref())
                    .map_or(0, |i| i + 1);
                let index = (current + if key == "left" { n - 1 } else { 1 }) % n;
                let name = index.checked_sub(1).map(|i| menu.peers[i].name.clone());
                menu.choose(name);
                self.rebuild_meter();
            }
            "enter" | "space" if !event.is_held && count > 0 => {
                let id = menu.rows[menu.cursor].id.clone();
                self.inspect_process(Some(id));
            }
            "escape" if !event.is_held && menu.inspect.is_some() => self.inspect_process(None),
            "escape" if !event.is_held => self.toggle_meter(),
            _ => return,
        }
        window.prevent_default();
        cx.stop_propagation();
        cx.notify();
    }

    pub(crate) fn meter_button(&self, light: bool, cx: &Context<Self>) -> impl IntoElement {
        let meters = self.sample.as_ref().map_or(Meters::default(), |s| s.meters);
        let theme = Theme::new(light);
        let shortcut = if cfg!(target_os = "macos") {
            "⌘8"
        } else {
            "Ctrl 8"
        };
        div()
            .id("meter-menu")
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(6.))
            .p(px(9.))
            .rounded(px(7.))
            .bg(rgb(if self.module == Module::Meters {
                theme.selected
            } else {
                theme.panel
            }))
            .cursor_pointer()
            .hover(move |s| s.bg(rgb(theme.selected)))
            .on_click(cx.listener(|v, _, _, cx| {
                v.toggle_meter();
                cx.notify();
            }))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .text_size(px(13.))
                    .child(Module::Meters.nav_label())
                    .child(
                        div()
                            .text_color(rgb(theme.muted))
                            .text_size(px(11.))
                            .child(shortcut),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap(px(6.))
                    .children(metrics(meters).map(|(name, value)| {
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .text_size(px(12.))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(rgb(theme.muted))
                                    .child(name),
                            )
                            .child(value_text(value))
                            .child(theme.bar(value))
                    })),
            )
    }

    pub(crate) fn meter_panel(&self, light: bool, cx: &Context<Self>) -> impl IntoElement {
        let theme = Theme::new(light);
        let menu = &self.meter;
        let local = self.sample.as_ref().map_or(Meters::default(), |s| s.meters);
        let devices = std::iter::once((None, local)).chain(menu.peers.iter().map(|p| {
            (
                Some(p.name.as_str()),
                Meters {
                    cpu: p.cpu,
                    ram: p.ram,
                    disk: p.disk,
                },
            )
        }));
        let mut panel = div()
            .flex()
            .flex_col()
            .size_full()
            .gap(px(5.))
            .text_size(px(13.));
        for (i, (name, meters)) in devices.enumerate() {
            let selected = menu.device.as_deref() == name;
            let device = name.map(str::to_owned);
            panel = panel.child(
                div()
                    .id(("meter-device", i))
                    .flex()
                    .flex_none()
                    .items_center()
                    .px(px(14.))
                    .h(px(52.))
                    .gap(px(18.))
                    .rounded(px(7.))
                    .bg(rgb(if selected {
                        theme.selected
                    } else {
                        theme.panel
                    }))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(theme.selected)))
                    .on_click(cx.listener(move |v, _, _, cx| {
                        v.meter.choose(device.clone());
                        v.rebuild_meter();
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(name.unwrap_or("This computer").to_owned()),
                    )
                    .children(metrics(meters).map(|(label, value)| {
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(
                                div()
                                    .flex()
                                    .justify_between()
                                    .child(div().text_color(rgb(theme.muted)).child(label))
                                    .child(value_text(value)),
                            )
                            .child(theme.bar(value))
                    })),
            );
        }
        let mut heading = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(12.))
            .mt(px(10.))
            .h(px(38.));
        if let Some(id) = &menu.inspect {
            heading = heading
                .child(
                    div()
                        .id("meter-back")
                        .cursor_pointer()
                        .rounded(px(5.))
                        .py(px(8.))
                        .px(px(10.))
                        .bg(rgb(theme.panel))
                        .hover(move |s| s.bg(rgb(theme.selected)))
                        .child("Back   Esc")
                        .on_click(cx.listener(|v, _, _, cx| {
                            v.inspect_process(None);
                            cx.notify();
                        })),
                )
                .child(div().flex_1().truncate().child(format!(
                    "{} · PID {}   /   Parent and children",
                    id.name, id.pid
                )));
        } else {
            heading = heading.child(
                div()
                    .flex_1()
                    .truncate()
                    .text_size(px(16.))
                    .child("Busy processes, agents and children"),
            );
        }
        let hint = if menu.peers.is_empty() {
            "↑ ↓  Select     ↵  Inspect"
        } else {
            "← →  Device     ↑ ↓  Select     ↵  Inspect"
        };
        panel = panel.child(
            heading.child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(theme.muted))
                    .child(hint),
            ),
        );
        if menu.rows.is_empty() {
            return panel.child(div().text_color(rgb(theme.muted)).child(
                if menu.inspect.is_some() {
                    "This process is no longer in the sample."
                } else if menu.local.is_none() && menu.device.is_none() {
                    "Reading processes…"
                } else {
                    "No processes reported."
                },
            ));
        }
        let rows = Rc::clone(&menu.rows);
        let selected = menu.cursor;
        let dashboard = cx.entity().downgrade();
        let header =
            columns(["Process", "PID", "Parent", "Agent", "CPU", "Memory"].map(str::to_owned));
        panel
            .child(div().flex_none().text_color(rgb(theme.muted)).child(header))
            .child(
                uniform_list("meter-processes", rows.len(), move |range, _, _| {
                    range
                        .map(|i| {
                            let row = &rows[i];
                            let source = Rc::clone(&rows);
                            let dashboard = dashboard.clone();
                            div()
                                .id(("meter-process", row.id.pid as usize))
                                .h(px(38.))
                                .rounded(px(5.))
                                .bg(rgb(if i == selected {
                                    theme.selected
                                } else {
                                    theme.panel
                                }))
                                .cursor_pointer()
                                .hover(move |s| s.bg(rgb(theme.selected)))
                                .child(columns([
                                    row.id.name.clone(),
                                    row.id.pid.to_string(),
                                    row.parent.clone(),
                                    row.agent.clone(),
                                    format!("{:.1}%", row.cpu),
                                    fmt_bytes(row.memory),
                                ]))
                                .on_click(move |_, _, cx| {
                                    let _ = dashboard.update(cx, |v, cx| {
                                        if Rc::ptr_eq(&v.meter.rows, &source) {
                                            v.inspect_process(Some(source[i].id.clone()));
                                            cx.notify();
                                        }
                                    });
                                })
                        })
                        .collect()
                })
                .track_scroll(menu.scroll.clone())
                .w_full()
                .flex_1()
                .min_h(px(76.)),
            )
    }
}

fn columns(values: [String; 6]) -> impl IntoElement {
    let [name, pid, parent, agent, cpu, memory] = values;
    div()
        .h(px(38.))
        .flex()
        .items_center()
        .px(px(12.))
        .gap(px(10.))
        .child(div().flex_1().min_w_0().truncate().child(name))
        .child(div().w(px(70.)).child(pid))
        .child(div().flex_1().min_w_0().truncate().child(parent))
        .child(div().flex_1().min_w_0().truncate().child(agent))
        .child(div().w(px(78.)).text_right().child(cpu))
        .child(div().w(px(90.)).text_right().child(memory))
}

fn metrics(meters: Meters) -> [(&'static str, Option<u32>); 3] {
    [
        ("CPU", meters.cpu),
        ("RAM", meters.ram),
        ("Disk", meters.disk),
    ]
}

#[derive(Clone, Copy)]
struct Theme {
    panel: u32,
    muted: u32,
    selected: u32,
    rail: u32,
    fill: u32,
}

impl Theme {
    fn new(light: bool) -> Self {
        if light {
            Self {
                panel: 0xf5f4f1,
                muted: 0x5d5a54,
                selected: 0xdcd7ce,
                rail: 0xc5bfb6,
                fill: 0x49453f,
            }
        } else {
            Self {
                panel: 0x1b1b1b,
                muted: 0xbcbab5,
                selected: 0x403c36,
                rail: 0x57534e,
                fill: 0xefe7d8,
            }
        }
    }

    fn bar(self, value: Option<u32>) -> impl IntoElement {
        div()
            .w_full()
            .h(px(3.))
            .rounded(px(2.))
            .bg(rgb(self.rail))
            .children(value.map(|pct| {
                div()
                    .w(relative(pct as f32 / 100.))
                    .h_full()
                    .rounded(px(2.))
                    .bg(rgb(self.fill))
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(pid: u32, parent: Option<u32>, agent: Option<&'static str>) -> Reading<'static> {
        Reading {
            pid,
            parent,
            agent,
            started: Some(100),
            name: "worker",
            cpu: pid as f32,
            memory: 0,
        }
    }

    #[test]
    fn busy_rows_include_quiet_agent_descendants_once_and_drill_one_generation() {
        let sample = || {
            vec![
                process(1, None, Some("Codex")),
                process(2, Some(1), None),
                process(3, Some(2), None),
                process(4, None, None),
                process(5, None, None),
                process(6, None, None),
                process(7, None, None),
                process(8, None, None),
                process(9, Some(3), None),
            ]
        };
        let rows = project(sample(), None);
        assert_eq!(
            rows.iter().map(|r| r.id.pid).collect::<Vec<_>>(),
            [9, 8, 7, 6, 5, 3, 2, 1]
        );
        assert_eq!(rows[0].agent, "Codex · 1");
        assert_eq!(rows[0].parent, "worker · 3");
        let family = project(sample(), Some(&rows[6].id));
        assert_eq!(
            family.iter().map(|r| r.id.pid).collect::<Vec<_>>(),
            [2, 1, 3]
        );
    }

    #[test]
    fn ambiguous_reused_or_cyclic_parents_do_not_transfer_agent_identity() {
        let mut early = process(4, Some(1), None);
        early.started = Some(90);
        let rows = project(
            vec![
                process(1, None, Some("Codex")),
                early,
                process(5, None, Some("omp")),
                process(5, None, None),
                process(6, Some(5), None),
                process(7, Some(8), Some("Claude")),
                process(8, Some(7), None),
            ],
            None,
        );
        for pid in [4, 6, 8] {
            let row = rows.iter().find(|r| r.id.pid == pid).unwrap();
            assert_eq!(row.parent, "—");
            assert_eq!(row.agent, "—");
        }
        let old = Identity {
            pid: 1,
            started: Some(80),
            name: "worker".into(),
        };
        assert!(project(vec![process(1, None, None)], Some(&old)).is_empty());
        assert_eq!(agent_executable("codex-helper"), None);
    }

    #[test]
    fn partial_peer_samples_keep_reported_evidence_without_borrowing_a_local_parent() {
        let remote = || Reading {
            started: None,
            agent: Some("Codex"),
            ..process(42, Some(17), None)
        };
        let rows = project(vec![remote()], None);
        assert_eq!(rows[0].parent, "PID 17");
        assert_eq!(rows[0].agent, "Codex");
        let local = process(42, Some(17), None);
        assert!(project(vec![local], Some(&rows[0].id)).is_empty());
    }

    #[test]
    fn a_departed_peer_never_carries_its_selection_to_a_local_pid() {
        let mut menu = Menu::default();
        menu.choose(Some("Station".into()));
        menu.inspect = Some(Identity {
            pid: 42,
            started: None,
            name: "worker".into(),
        });
        menu.replace_peers(Vec::new());
        assert!(menu.device.is_none());
        assert!(menu.inspect.is_none());
        assert!(menu.rows.is_empty());
    }
}
