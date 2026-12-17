//! The Fleet devices tab: one list of known computers, per-device maps,
//! remote server management and the key-exchange pairing helper.

use gpui::{
    div, point, px, rgb, rgba, Context, Hsla, IntoElement, InteractiveElement, ParentElement, Path,
    PathBuilder, Pixels, SharedString, StatefulInteractiveElement, Styled, Window,
};

use gpui::prelude::FluentBuilder as _;

use crate::charts::{series_color, GRID, INK_DIM};
use crate::dashboard::{field_box, map_button, DashboardView};
use crate::devices::{DeviceState, DeviceStatus, HelperProc, HelperReport, HelperService};

const CARD_W: f32 = 190.0;
const CARD_H: f32 = 56.0;
const ROW_GAP: f32 = 12.0;
const COL_GAP: f32 = 32.0;

#[derive(Clone)]
pub struct MapNode {
    x: f32,
    y: f32,
    title: String,
    detail: String,
    color: u32,
    kind: &'static str,
}

struct DeviceMap {
    width: f32,
    height: f32,
    nodes: Vec<MapNode>,
    edges: Vec<(usize, usize)>,
}

impl DeviceMap {
    fn from_report(report: &HelperReport, groups: &[crate::config::GroupDef], span: f32) -> Self {
        let processes = &report.processes;
        let services = &report.services;
        let rows = processes.len().max(services.len()).max(1);
        let width = span.max(640.0);
        let height = 110.0 + rows as f32 * (CARD_H + ROW_GAP);
        let mut nodes = vec![MapNode {
            x: width / 2.0 - CARD_W / 2.0,
            y: 16.0,
            title: if report.host.is_empty() {
                "Device".to_string()
            } else {
                report.host.clone()
            },
            detail: if report.os.is_empty() {
                String::new()
            } else {
                report.os.clone()
            },
            color: 0x8FC6FF,
            kind: "Device",
        }];
        let mut edges = Vec::new();
        for (index, proc) in processes.iter().enumerate().take(12) {
            nodes.push(MapNode {
                x: 20.0,
                y: 120.0 + index as f32 * (CARD_H + ROW_GAP),
                title: proc.name.clone(),
                detail: format!("pid {} · CPU {:.1}%", proc.pid, proc.cpu),
                color: process_color(&proc.name, groups),
                kind: "Process",
            });
        }
        let process_base = nodes.len();
        for (index, service) in services.iter().enumerate().take(12) {
            nodes.push(MapNode {
                x: width - CARD_W - 20.0,
                y: 120.0 + index as f32 * (CARD_H + ROW_GAP),
                title: service.name.clone(),
                detail: format_ports(service),
                color: series_color(3),
                kind: "Listener",
            });
            if let Some(pid) = service.pid {
                for (offset, proc) in processes.iter().enumerate() {
                    if proc.pid == pid {
                        edges.push((process_base + offset, process_base + index));
                        break;
                    }
                }
            }
        }
        Self { width, height, nodes, edges }
    }

    fn from_local(
        processes: &[crate::sampler::ProcRow],
        groups: &[crate::config::GroupDef],
        span: f32,
    ) -> Self {
        let mut report = HelperReport::default();
        report.host = sysinfo::System::host_name().unwrap_or_else(|| "This device".into());
        report.os = format!(
            "{} {}",
            sysinfo::System::name().unwrap_or_default(),
            sysinfo::System::os_version().unwrap_or_default()
        );
        report.processes = processes
            .iter()
            .take(6)
            .map(|row| HelperProc {
                pid: row.pid,
                name: row.name.clone(),
                cpu: row.cpu_pct.max(0.0) as f64,
                mem: row.mem_bytes,
            })
            .collect();
        Self::from_report(&report, groups, span)
    }
}

fn process_color(name: &str, groups: &[crate::config::GroupDef]) -> u32 {
    let group = crate::groups::group_name(groups, name);
    if group == crate::groups::OTHER_GROUP {
        0xA9B3C3
    } else {
        crate::groups::group_color(group)
    }
}

fn format_ports(service: &HelperService) -> String {
    if service.ports.is_empty() {
        "no ports shown".to_string()
    } else {
        let ports: Vec<String> = service.ports.iter().take(4).map(|p| p.to_string()).collect();
        format!("listening :{}", ports.join(", "))
    }
}

fn device_map_element(map: &DeviceMap, selected: Option<usize>, cx: &Context<DashboardView>) -> gpui::AnyElement {
    let width = map.width.max(320.0);
    let height = map.height.max(160.0);
    let zoom = 1.0f32.min(width / map.width).max(0.4);
    let _ = cx;
    let mut viewport = div()
        .id("device-map")
        .relative()
        .w(px(width))
        .h(px(height))
        .flex_none()
        .overflow_hidden()
        .rounded(px(8.0))
        .bg(rgb(0x141820))
        .child(device_map_edges(map, zoom));
    for (index, node) in map.nodes.iter().enumerate() {
        let left = node.x * zoom;
        let top = node.y * zoom;
        let active = selected == Some(index);
        let kind = SharedString::from(node.kind);
        let title = SharedString::from(node.title.clone());
        let detail = SharedString::from(node.detail.clone());
        let color = node.color;
        let mut card = div()
            .id(SharedString::from(format!("device-node-{index}")))
            .absolute()
            .left(px(left))
            .top(px(top))
            .w(px(CARD_W * zoom))
            .h(px(CARD_H * zoom))
            .overflow_hidden()
            .rounded(px(7.0 * zoom))
            .border_1()
            .border_color(rgb(color))
            .bg(rgb(if active { 0x34445C } else { 0x222A36 }))
            .hover(|style| style.bg(rgb(0x303D50)))
            .flex()
            .flex_col()
            .gap(px(2.0 * zoom))
            .p(px(7.0 * zoom));
        if zoom >= 0.9 {
            card = card
                .child(div().flex().items_center().gap(px(4.0 * zoom))
                    .child(div().truncate().text_size(px(10.0 * zoom)).text_color(rgb(color)).child(kind))
                    .child(div().truncate().text_size(px(13.0 * zoom)).child(title)))
                .child(div().truncate().text_size(px(10.0 * zoom)).text_color(rgb(INK_DIM)).child(detail));
        } else {
            card = card.child(div().truncate().text_size(px(12.0 * zoom)).child(title));
        }
        viewport = viewport.child(card);
    }
    viewport.into_any_element()
}

fn device_map_edges(map: &DeviceMap, zoom: f32) -> impl IntoElement {
    let nodes = map.nodes.clone();
    let edges = map.edges.clone();
    gpui::canvas(
        move |bounds, _, _| {
            let mut painted: Vec<(Path<Pixels>, Hsla)> = Vec::new();
            for (source, target) in &edges {
                let from = &nodes[*source];
                let to = &nodes[*target];
                let sx = bounds.origin.x + px((from.x + CARD_W) * zoom);
                let sy = bounds.origin.y + px((from.y + CARD_H / 2.0) * zoom);
                let tx = bounds.origin.x + px(to.x * zoom);
                let ty = bounds.origin.y + px((to.y + CARD_H / 2.0) * zoom);
                let gx = sx + px(COL_GAP / 2.0 * zoom);
                let mut builder = PathBuilder::stroke(px(1.2));
                builder.move_to(point(sx, sy));
                builder.line_to(point(gx, sy));
                builder.line_to(point(gx, ty));
                builder.line_to(point(tx, ty));
                if let Ok(path) = builder.build() {
                    painted.push((path, rgba(0x8FC6FF90).into()));
                }
            }
            // dotted backdrop grid
            let width = f32::from(bounds.size.width);
            let height = f32::from(bounds.size.height);
            for row in 1..6 {
                let y = bounds.origin.y + px(height * row as f32 / 6.0);
                let mut builder = PathBuilder::stroke(px(0.8));
                let mut x = 0.0;
                while x < width {
                    builder.move_to(point(bounds.origin.x + px(x), y));
                    builder.line_to(point(bounds.origin.x + px((x + 3.0).min(width)), y));
                    x += 9.0;
                }
                if let Ok(path) = builder.build() {
                    painted.push((path, rgba(GRID << 8).into()));
                }
            }
            painted
        },
        move |_, painted, window, _| {
            for (path, color) in painted {
                window.paint_path(path, color);
            }
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

fn status_dot(state: DeviceState) -> impl IntoElement {
    div()
        .w(px(8.0))
        .h(px(8.0))
        .rounded_full()
        .bg(rgb(state.color()))
}

fn fmt_ago(seconds: Option<f64>, now: f64) -> String {
    match seconds {
        Some(at) if at > 0.0 && now >= at => {
            let age = (now - at) as u64;
            if age < 60 {
                format!("{age}s ago")
            } else if age < 3600 {
                format!("{}m ago", age / 60)
            } else {
                format!("{}h ago", age / 3600)
            }
        }
        _ => "never".to_string(),
    }
}

impl DashboardView {
    pub(crate) fn devices_panel(&self, window: &Window, cx: &Context<Self>) -> gpui::Div {
        let now = crate::dashboard::now_seconds();
        let mut body = div().flex().flex_col().gap(px(10.0));
        let reachable = self.devices.iter().filter(|d| d.state == DeviceState::Ok).count();
        let tools = div().flex().flex_wrap().gap(px(6.0)).items_center()
            .child(div().text_size(px(12.0)).text_color(rgb(INK_DIM))
                .child(format!("{} devices · {} reachable", self.devices.len(), reachable)))
            .child(map_button("device-link", "Link a device…").on_click(cx.listener(|view, _, _, cx| {
                view.device_form_open = true;
                view.device_form_edit = None;
                view.device_draft_id.clear();
                view.device_draft_name.clear();
                view.device_draft_host.clear();
                view.device_draft_user.clear();
                view.device_draft_helper.clear();
                cx.notify();
            })))
            .child(map_button("device-refresh", "Refresh probes").on_click(|_, _, cx| {
                crate::panels::request_probe_now(cx);
            }))
            .child(map_button("pair-key", if self.pair_generated { "Device key ready" } else { "Generate device key…" })
                .on_click(cx.listener(|view, _, _, cx| {
                    if !view.pair_generated {
                        crate::panels::request_generate_key(cx);
                        view.pair_generated = true;
                    }
                    cx.notify();
                })));
        body = body.child(tools);

        if self.device_form_open {
            body = body.child(self.device_form(cx));
        }

        // One list of devices.
        body = body.child(div().flex()
            .child(cell_text("Device", 170.))
            .child(cell_text("Host", 190.))
            .child(cell_text("State", 110.))
            .child(cell_text("CPU", 130.))
            .child(cell_text("Memory", 130.))
            .child(cell_text("Top process", 170.))
            .child(cell_text("Probed", 90.)));
        for (index, device) in self.devices.iter().enumerate() {
            let selected = self.device_selected.as_deref() == Some(device.id.as_str());
            let name: SharedString = device.display_name().to_string().into();
            let host: SharedString = device.host.clone().into();
            let state_label: SharedString = device.state.label().into();
            let cpu = device.load_share().unwrap_or(0.0);
            let mem = device.mem_share().unwrap_or(0.0);
            let top = device
                .report
                .as_ref()
                .and_then(|report| report.processes.first().map(|proc| proc.name.clone()))
                .unwrap_or_else(|| "—".to_string());
            let color = crate::groups::group_color(&top);
            let _ = color;
            let id = device.id.clone();
            body = body.child(
                div()
                    .id(SharedString::from(format!("device-row-{index}")))
                    .h(px(34.0))
                    .flex()
                    .items_center()
                    .rounded(px(5.0))
                    .when(selected, |row| row.bg(rgb(0x2E3542)))
                    .when(!selected, |row| row.hover(|style| style.bg(rgb(0x262C38))))
                    .cursor_pointer()
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.device_selected = Some(id.clone());
                        cx.notify();
                    }))
                    .child(div().w(px(170.)).flex().items_center().gap(px(6.0))
                        .child(status_dot(device.state))
                        .child(div().truncate().text_size(px(13.0)).child(name)))
                    .child(cell_text(host, 190.))
                    .child(div().w(px(110.)).flex_none().text_size(px(12.0))
                        .text_color(rgb(device.state.color())).child(state_label))
                    .child(div().w(px(130.)).flex_none().child(
                        crate::charts::meter_bar(cpu as f32, device.state.color(), 110., 8.)))
                    .child(div().w(px(130.)).flex_none().child(
                        crate::charts::meter_bar(mem as f32, 0x8FC6FF, 110., 8.)))
                    .child(cell_text(top, 170.))
                    .child(cell_text(fmt_ago(device.probed_at, now), 90.)),
            );
        }
        if self.devices.is_empty() {
            body = body.child(div().text_size(px(12.0))
                .child("No devices configured. Link a device… to manage servers from here."));
        }

        // Per-device detail: map view plus pairing.
        if let Some(device) = self.selected_device() {
            body = body.child(self.device_detail(device, window, cx));
        }
        body
    }

    fn selected_device(&self) -> Option<&DeviceStatus> {
        let id = self.device_selected.as_deref().or_else(|| {
            self.devices.iter().map(|device| device.id.as_str()).next()
        })?;
        self.devices.iter().find(|device| device.id == id)
    }

    fn device_form(&self, cx: &Context<Self>) -> gpui::AnyElement {
        let fields = [
            ("Device id", self.device_draft_id.as_str()),
            ("Display name", self.device_draft_name.as_str()),
            ("Host or IP", self.device_draft_host.as_str()),
            ("SSH user (optional)", self.device_draft_user.as_str()),
            ("Helper path on device (optional)", self.device_draft_helper.as_str()),
        ];
        let mut form = div().id("device-form").flex().flex_col().gap(px(8.0))
            .p(px(12.0)).rounded(px(10.0)).bg(rgb(0x22262E)).border_1().border_color(rgb(0x3A4152))
            .child(div().text_size(px(15.0)).child(if self.device_form_edit.is_some() { "Edit device" } else { "Link a device" }))
            .child(div().text_size(px(12.0)).text_color(rgb(INK_DIM))
                .child("Tab between fields, Enter to save. The device must run the read-only fleet-helper collector; the pairing box below installs a restricted SSH key."));
        for (index, (label, value)) in fields.iter().enumerate() {
            form = form.child(div().flex().items_center().gap(px(8.0))
                .child(div().w(px(210.)).flex_none().text_size(px(12.0)).text_color(rgb(INK_DIM)).child(*label))
                .child(field_box(
                    SharedString::from(format!("device-field-{index}")),
                    value,
                    self.device_form_field == index,
                    rgb(0xF0EEE9),
                ).on_click({
                    let index = index;
                    cx.listener(move |view, _, _, cx| {
                        view.device_form_field = index;
                        cx.notify();
                    })
                })));
        }
        form.child(
            div().flex().items_center().gap(px(6.0))
                .child(map_button("device-save", "Save device").on_click(cx.listener(|view, _, _, cx| {
                    view.save_device_form(cx);
                })))
                .child(map_button("device-cancel", "Cancel").on_click(cx.listener(|view, _, _, cx| {
                    view.device_form_open = false;
                    cx.notify();
                }))),
        ).into_any_element()
    }

    fn device_detail(&self, device: &DeviceStatus, window: &Window, cx: &Context<Self>) -> gpui::Div {
        let mut detail = div().flex().flex_col().gap(px(10.0))
            .p(px(12.0)).rounded(px(10.0)).bg(rgb(0x22262E)).border_1().border_color(rgb(0x3A4152));
        let heading = format!("{} — {}", device.display_name(), device.host);
        detail = detail.child(div().text_size(px(15.0)).child(heading));

        // Map view for this device.
        let map_width = (f32::from(window.viewport_size().width) - 96.0).max(640.0);
        if device.is_self {
            let map = DeviceMap::from_local(&self.processes, &self.groups, map_width);
            detail = detail
                .child(div().text_size(px(11.0)).text_color(rgb(INK_DIM))
                    .child("Map view — processes colored by group, listeners linked by process id"))
                .child(device_map_element(&map, None, cx));
        } else if let Some(report) = &device.report {
            let map = DeviceMap::from_report(report, &self.groups, map_width);
            detail = detail
                .child(div().text_size(px(11.0)).text_color(rgb(INK_DIM))
                    .child("Map view — processes colored by group, listeners linked by process id"))
                .child(device_map_element(&map, None, cx));
        } else {
            detail = detail.child(div().flex().flex_col().gap(px(4.0)).p(px(16.0))
                .rounded(px(8.0)).bg(rgb(0x141820))
                .child(div().text_size(px(12.0)).text_color(rgb(INK_DIM))
                    .child(match &device.error {
                        Some(error) => format!("No helper report yet — {error}"),
                        None => "No helper report yet — the probe has not answered".to_string(),
                    }))
                .child(div().text_size(px(11.0)).text_color(rgb(INK_DIM))
                    .child("Copy the helper binary below, install the restricted key, and the map fills from the device's own report.")));
        }

        if device.is_self {
            detail = detail.child(div().text_size(px(12.0)).text_color(rgb(INK_DIM))
                .child("This machine is monitored locally; no pairing is needed."));
            return detail;
        }

        // Pairing and helper management.
        let mut pairing = div().flex().flex_col().gap(px(6.0))
            .child(div().text_size(px(13.0)).child("Restricted key exchange"));
        let key_preview = crate::panels::cached_public_key();
        match &key_preview {
            Some(line) => {
                pairing = pairing
                    .child(div().text_size(px(11.0)).text_color(rgb(INK_DIM))
                        .child("authorized_keys line (forced command, no forwarding, no pty):"))
                    .child(div().text_size(px(11.0)).truncate().text_color(rgb(0xDBCD97))
                        .child(line.clone()));
                if self.pair_confirm {
                    pairing = pairing.child(div().flex().items_center().gap(px(6.0))
                        .child(div().text_size(px(12.0)).text_color(rgb(0xFFCC80))
                            .child(format!("Install the restricted key on {} now?", device.host)))
                        .child(map_button("pair-install-yes", "Install key").on_click(cx.listener(|view, _, _, cx| {
                            view.pair_confirm = false;
                            if let Some(id) = view.device_selected.clone() {
                                crate::panels::request_install_key(&id, cx);
                            }
                            cx.notify();
                        })))
                        .child(map_button("pair-install-no", "Cancel").on_click(cx.listener(|view, _, _, cx| {
                            view.pair_confirm = false;
                            cx.notify();
                        }))));
                } else {
                    pairing = pairing.child(map_button("pair-install", format!("Install key on {}…", device.host))
                        .on_click(cx.listener(|view, _, _, cx| {
                            view.pair_confirm = true;
                            cx.notify();
                        })));
                }
                pairing = pairing.child(map_button("deploy-helper", format!("Copy helper binary to {}…", device.host))
                    .on_click(cx.listener(|view, _, _, cx| {
                        if let Some(id) = view.device_selected.clone() {
                            crate::panels::request_deploy_helper(&id, cx);
                        }
                        cx.notify();
                    })));
            }
            None => {
                pairing = pairing.child(div().text_size(px(12.0)).text_color(rgb(INK_DIM))
                    .child("Generate the device key first; the private half never leaves this machine."));
            }
        }
        if let Some(result) = &self.pair_result {
            pairing = pairing.child(div().text_size(px(12.0))
                .text_color(match result {
                    Ok(_) => rgb(0x91D9A9),
                    Err(_) => rgb(0xFF6961),
                })
                .child(match result {
                    Ok(text) => text.clone(),
                    Err(error) => format!("Failed: {error}"),
                }));
        }
        detail = detail.child(pairing);
        if let Some(report) = &device.report {
            detail = detail.child(div().text_size(px(12.0)).text_color(rgb(INK_DIM)).child(format!(
                "helper report — {} · {} · load {:.2} · {} processes · {} listeners",
                report.host,
                report.os,
                report.load1.unwrap_or(0.0),
                report.processes.len(),
                report.services.len(),
            )));
        } else if let Some(error) = &device.error {
            detail = detail.child(div().text_size(px(12.0)).text_color(rgb(0xFF6961))
                .child(format!("probe failed: {error}")));
        }
        detail
    }
}

fn cell_text(label: impl Into<SharedString>, width: f32) -> gpui::Div {
    div().w(px(width)).flex_none().overflow_hidden()
        .text_size(px(12.0)).text_color(rgb(0xBDBBB6))
        .child(label.into())
}
