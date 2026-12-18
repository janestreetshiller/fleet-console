use crate::{
    dashboard::{DashboardView, Module},
    quickview::fmt_bytes,
};
use fleet_agent::resources::{Agent, FleetActions, Issue, Receipt, Resource};
use gpui::{div, prelude::*, px, rgb, Context, FontWeight, KeyDownEvent, Window, WindowAppearance};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

type Observation = Result<Issue, String>;
const COUNT: usize = Resource::ALL.len();
const CPU: usize = Resource::Cpu as usize;

#[derive(Default)]
pub struct Activity {
    selected: usize,
    observations: [Option<Observation>; COUNT],
    draft: Option<u8>,
    results: [Option<Result<Receipt, String>>; COUNT],
    pending: Option<Arc<AtomicBool>>,
    sampling: bool,
    sampled: Option<(Module, Instant)>,
    initial_free: Option<u64>,
    pub active: bool,
}

impl Drop for Activity {
    fn drop(&mut self) {
        self.cancel();
    }
}
impl Activity {
    fn select(&mut self, index: usize) {
        if self.selected != index && self.pending.is_none() {
            self.selected = index;
            self.sampled = None;
        }
    }

    fn cpu(&self) -> Option<&Issue> {
        self.observations[CPU]
            .as_ref()?
            .as_ref()
            .ok()
            .filter(|issue| issue.cpu_percent.is_some())
    }

    fn proposed(&self) -> Option<u8> {
        let current = self.cpu()?.cpu_percent?;
        Some(
            self.draft
                .unwrap_or(if current == 0 { 20 } else { current }),
        )
    }

    fn step_cpu(&mut self, step: i16) {
        if let Some(value) = self.proposed() {
            self.draft = Some((i16::from(value) + step).clamp(1, 100) as u8);
        }
    }

    fn cancel(&self) {
        if let Some(flag) = &self.pending {
            flag.store(true, Ordering::Release);
        }
    }
}

impl DashboardView {
    pub fn refresh_activity(&mut self, cx: &mut Context<Self>) {
        let a = &mut self.activity;
        let module = self.module;
        if !matches!(module, Module::Activity | Module::Processes)
            || !a.active
            || a.pending.is_some()
            || a.sampling
            || a.sampled.is_some_and(|(source, at)| {
                source == module && at.elapsed() < Duration::from_secs(5)
            })
        {
            return;
        }
        a.sampling = true;
        let previous = a.sampled;
        let selected = a.selected;
        let work = cx.background_spawn(async move {
            let agent = Agent::local().map_err(|e| e.to_string());
            Resource::ALL.map(|kind| {
                if module == Module::Processes {
                    if kind != Resource::Cpu {
                        return None;
                    }
                    return agent
                        .as_ref()
                        .map_err(Clone::clone)
                        .and_then(|agent| agent.controlled_cpu().map_err(|e| e.to_string()))
                        .transpose();
                }
                Some(
                    agent
                        .as_ref()
                        .map_err(Clone::clone)
                        .and_then(|agent| agent.inspect(kind)),
                )
            })
        });
        cx.spawn(async move |this, cx| {
            let rows = work.await;
            let _ = this.update(cx, |view, cx| {
                let a = &mut view.activity;
                a.sampling = false;
                if a.selected == selected && a.sampled == previous
                    && a.pending.is_none()
                    && a.active
                    && view.module == module
                {
                    let old = a.cpu().and_then(|i| i.preview.as_ref());
                    let new = rows[CPU].as_ref().and_then(|r| r.as_ref().ok()).and_then(|i| i.preview.as_ref());
                    if !matches!((old, new), (Some(x), Some(y)) if x.target == y.target && x.expected_revision == y.expected_revision) {
                        a.draft = None;
                    }
                    a.observations = rows;
                    a.sampled = Some((module, Instant::now()));
                    cx.notify();
                } else if view.module != module {
                    view.refresh_activity(cx);
                }
            });
        })
        .detach();
    }

    fn apply_selected(&mut self, cx: &mut Context<Self>) {
        let index = self.activity.selected;
        self.apply_resource(index, self.activity.proposed(), cx);
    }

    fn apply_resource(&mut self, selected: usize, level: Option<u8>, cx: &mut Context<Self>) {
        let a = &mut self.activity;
        if a.pending.is_some() || !a.active {
            return;
        }
        let Some(Ok(issue)) = &mut a.observations[selected] else {
            return;
        };
        if selected == CPU && !level.is_some_and(|n| issue.plan_cpu(n).is_ok()) {
            return;
        }
        let Some(mut request) = issue.preview.clone() else {
            return;
        };
        request.confirm = true;
        let cancel = Arc::new(AtomicBool::new(false));
        a.pending = Some(cancel.clone());
        a.results[selected] = None;
        cx.notify();
        let work = cx.background_spawn(async move {
            Agent::local()
                .and_then(|agent| agent.execute(request, &cancel))
                .map_err(|e| format!("{e:#}"))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |view, cx| {
                let a = &mut view.activity;
                a.pending = None;
                a.observations = Default::default();
                a.draft = None;
                a.sampled = None;
                a.results[selected] = Some(result);
                view.refresh_activity(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub fn activity_keys(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = &event.keystroke;
        if self.module == Module::Processes
            || (self.module == Module::Activity && self.activity.selected == CPU)
        {
            let a = &mut self.activity;
            if key.key == "escape" && a.pending.is_some() {
                a.cancel();
            } else if key.modifiers.control
                && !key.modifiers.alt
                && !key.modifiers.platform
                && a.pending.is_none()
                && a.cpu().is_some()
            {
                let step = if key.modifiers.shift { 10 } else { 1 };
                let proposed = a.proposed();
                match key.key.as_str() {
                    "left" => a.step_cpu(-step),
                    "right" => a.step_cpu(step),
                    "enter" if !event.is_held => self.apply_resource(CPU, proposed, cx),
                    "backspace" if !event.is_held => self.apply_resource(CPU, Some(0), cx),
                    _ => return,
                }
            } else if self.module == Module::Processes || key.modifiers.modified() {
                return;
            } else {
                return self.resource_keys(event, window, cx);
            }
            window.prevent_default();
            cx.stop_propagation();
            cx.notify();
            return;
        }
        self.resource_keys(event, window, cx);
    }

    fn resource_keys(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.module != Module::Activity || event.is_held || event.keystroke.modifiers.modified()
        {
            return;
        }
        let a = &mut self.activity;
        match event.keystroke.key.as_str() {
            "escape" => a.cancel(),
            _ if a.pending.is_some() => return,
            "left" | "up" => a.select((a.selected + COUNT - 1) % COUNT),
            "right" | "down" | "tab" => a.select((a.selected + 1) % COUNT),
            "enter" | "space" => self.apply_selected(cx),
            _ => return,
        }
        window.prevent_default();
        cx.stop_propagation();
        cx.notify();
    }

    fn cpu_controls(&self, cx: &Context<Self>) -> gpui::Div {
        let a = &self.activity;
        let mut row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .text_size(px(13.));
        let Some(level) = a.proposed() else {
            return row;
        };
        let current = a.cpu().and_then(|i| i.cpu_percent);
        let button = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .flex()
                .items_center()
                .justify_center()
                .h(px(38.))
                .min_w(px(38.))
                .px(px(10.))
                .rounded(px(7.))
                .bg(rgb(0x343a48))
                .text_color(rgb(0xf0eee9))
                .hover(|s| s.opacity(0.82))
                .cursor_pointer()
                .child(label)
        };
        for (id, label, step) in [("less-cpu", "−", -1), ("more-cpu", "+", 1)] {
            if step == 1 {
                row = row.child(
                    div()
                        .w(px(52.))
                        .flex()
                        .justify_center()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!("{level}%")),
                );
            }
            row = row.child(button(id, label).text_size(px(18.)).on_click(cx.listener(
                move |view, _, _, cx| {
                    view.activity.step_cpu(step);
                    cx.notify();
                },
            )));
        }
        row = row.child("of one core · job + children");
        if current != Some(level) {
            row =
                row.child(
                    button("apply-cpu", "Apply   Ctrl ↵")
                        .bg(rgb(0xefe7d8))
                        .text_color(rgb(0x26221d))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.apply_resource(CPU, Some(level), cx)
                        })),
                );
        }
        if current != Some(0) {
            row = row.child(
                button("restore-cpu", "Restore   Ctrl ⌫")
                    .on_click(cx.listener(|view, _, _, cx| view.apply_resource(CPU, Some(0), cx))),
            );
        }
        row
    }

    pub(crate) fn process_budget(&self, cx: &Context<Self>) -> gpui::Div {
        let a = &self.activity;
        let mut panel = div().flex().flex_col().gap(px(8.)).text_size(px(13.));
        if let Some(issue) = a.cpu() {
            panel = panel.child(format!("{}    ·    {}", issue.title, issue.reading));
            if a.pending.is_none() {
                panel = panel.child(self.cpu_controls(cx));
            }
        } else {
            let note = match &a.observations[CPU] {
                Some(Err(e)) => format!("CPU control unavailable: {e}"),
                _ if a.sampled.is_none() => "Checking for a CPU grant…".into(),
                _ if cfg!(target_os = "linux") => "Read only   ·   Start a controllable job with fleet-agent run --grant-cpu 60 -- COMMAND".into(),
                _ => "Read only   ·   CPU budgets require Linux.".into(),
            };
            panel = panel.child(div().text_color(rgb(0xbcbab5)).child(note));
        }
        if a.pending.is_some() {
            panel = panel.child("Checking change…   Esc to cancel");
        } else if let Some(result) = &a.results[CPU] {
            panel = panel.child(match result {
                Ok(r) => format!(
                    "Last action: {}   ·   {}   ·   {}",
                    r.status, r.detail, r.request.request_id
                ),
                Err(e) => format!("CPU control failed: {e}"),
            });
        }
        panel
    }

    pub fn activity_panel(&mut self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let dark = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        let (bg, ink, muted, line, selected, accent) = if dark {
            (0x1b1b1b, 0xf0eee9, 0xbcbab5, 0x484642, 0x35322e, 0xefe7d8)
        } else {
            (0xf5f4f1, 0x20201f, 0x5d5a54, 0xd7d3ca, 0xe5dfd4, 0x282622)
        };
        let a = &self.activity;
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .bg(rgb(bg))
            .text_color(rgb(ink))
            .text_size(px(14.))
            .p(px(22.))
            .rounded(px(10.));
        let mut tabs = div().flex().items_center().gap(px(6.));
        for (i, kind) in Resource::ALL.into_iter().enumerate() {
            let label = match kind {
                Resource::Storage => "Storage",
                Resource::Cpu => "CPU",
                Resource::Gpu => "GPU",
                Resource::AgentCache => "Agent output",
            };
            let active = i == a.selected;
            tabs = tabs.child(
                div()
                    .id(("resource", i))
                    .px(px(18.))
                    .py(px(8.))
                    .rounded(px(6.))
                    .bg(rgb(if active { selected } else { bg }))
                    .font_weight(FontWeight::SEMIBOLD)
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(selected)))
                    .child(label)
                    .on_click(cx.listener(move |v, _, _, cx| {
                        if v.activity.pending.is_none() {
                            v.activity.select(i);
                            cx.notify();
                        }
                    })),
            );
        }
        body = body.child(
            tabs.child(
                div()
                    .ml(px(12.))
                    .text_size(px(12.))
                    .text_color(rgb(muted))
                    .child("←  →   Select"),
            ),
        );
        let mut panel = div()
            .flex()
            .flex_col()
            .gap(px(9.))
            .border_t_1()
            .border_color(rgb(line))
            .pt(px(16.));
        match a.observations[a.selected].as_ref() {
            None => panel = panel.child("Reading local activity…"),
            Some(Err(e)) => panel = panel.child(format!("Cannot verify this target: {e}")),
            Some(Ok(issue)) => {
                panel = panel
                    .child(
                        div()
                            .text_size(px(22.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(issue.title.clone()),
                    )
                    .child(div().text_size(px(16.)).child(issue.reading.clone()))
                    .child(div().text_color(rgb(muted)).child(issue.cause.clone()));
                if issue.cpu_percent.is_none() {
                    panel = panel.child(issue.effect.clone());
                }
                if let Some(flag) = &a.pending {
                    let text = if flag.load(Ordering::Acquire) {
                        "Cancellation requested · checking result"
                    } else {
                        "Fleet Agent is checking ownership and verifying the change…"
                    };
                    panel = panel.child(div().child(text)).child(
                        div()
                            .id("cancel-action")
                            .cursor_pointer()
                            .child("Cancel before change   Esc")
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.activity.cancel();
                                cx.notify();
                            })),
                    );
                } else if issue.cpu_percent.is_some() {
                    panel = panel.child(self.cpu_controls(cx));
                } else if let Some(request) = &issue.preview {
                    panel = panel.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(14.))
                            .mt(px(6.))
                            .child(
                                div()
                                    .id("fleet-resolve")
                                    .px(px(16.))
                                    .py(px(9.))
                                    .rounded(px(6.))
                                    .bg(rgb(accent))
                                    .text_color(rgb(bg))
                                    .cursor_pointer()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .hover(|s| s.opacity(0.85))
                                    .child(format!("{}    ↵", request.grant.label()))
                                    .on_click(cx.listener(|v, _, _, cx| v.apply_selected(cx))),
                            )
                            .child(div().text_color(rgb(muted)).child("Fleet Agent")),
                    );
                }
            }
        }
        body = body.child(panel);
        if let Some(result) = &a.results[a.selected] {
            let (summary, detail) = match result {
                Ok(receipt) => {
                    let status = if receipt.status == "verified" {
                        format!(
                            "Verified   {}  →  {}",
                            receipt.before.as_deref().unwrap_or("—"),
                            receipt.after.as_deref().unwrap_or("—")
                        )
                    } else {
                        receipt.status.clone()
                    };
                    (
                        status,
                        format!("{}   ·   {}", receipt.detail, receipt.request.request_id),
                    )
                }
                Err(e) => ("Could not verify the change".into(), e.clone()),
            };
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .p(px(12.))
                    .rounded(px(6.))
                    .bg(rgb(selected))
                    .child(summary)
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(muted))
                            .child(detail),
                    ),
            );
        }
        if let Some(s) = &self.sample {
            let mut summary = div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .pt(px(14.))
                .border_t_1()
                .border_color(rgb(line))
                .text_size(px(13.))
                .text_color(rgb(muted));
            if s.disk_total > 0 {
                let free = s.disk_available;
                let baseline = *self.activity.initial_free.get_or_insert(free);
                let change = if free < baseline {
                    "more used"
                } else {
                    "less used"
                };
                let delta = if free == baseline {
                    "no net change".to_owned()
                } else {
                    format!("{} {change}", fmt_bytes(free.abs_diff(baseline)))
                };
                summary = summary.child(format!(
                    "Startup volume   {} free   ·   {delta} since opening",
                    fmt_bytes(free)
                ));
            }
            summary = summary.child(format!(
                "CPU {}   ·   Memory {} of {}   ·   ↓ {}    ↑ {}",
                crate::sampler::value_text(s.meters.cpu),
                fmt_bytes(s.mem_used_bytes),
                fmt_bytes(s.mem_total_bytes),
                crate::quickview::fmt_rate(s.net_down_bps),
                crate::quickview::fmt_rate(s.net_up_bps)
            ));
            body = body.child(summary);
        }
        if !self.processes.is_empty() {
            let mut list = div()
                .flex()
                .flex_col()
                .gap(px(5.))
                .text_size(px(13.))
                .child(div().text_color(rgb(muted)).child("Recent CPU averages"));
            for p in self.processes.iter().take(5) {
                list = list.child(
                    div()
                        .flex()
                        .gap(px(16.))
                        .child(div().flex_1().truncate().child(p.name.clone()))
                        .child(
                            div()
                                .w(px(100.))
                                .text_color(rgb(muted))
                                .child(format!("PID {}", p.pid)),
                        )
                        .child(div().w(px(90.)).child(format!("{:.1}% CPU", p.cpu_pct)))
                        .child(div().w(px(92.)).child(fmt_bytes(p.mem_bytes))),
                );
            }
            body = body.child(list);
        }
        body
    }
}
