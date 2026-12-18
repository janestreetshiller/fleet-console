use crate::{
    dashboard::{DashboardView, Module},
    quickview::fmt_bytes,
};
use fleet_agent::resources::{Agent, Issue, Receipt, Resource};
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

#[derive(Default)]
pub struct Activity {
    selected: usize,
    observation: Option<Observation>,
    results: [Option<Result<Receipt, String>>; COUNT],
    pending: Option<Arc<AtomicBool>>,
    sampling: bool,
    sampled: Option<Instant>,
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
            self.observation = None;
            self.sampled = None;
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
        if self.module != Module::Activity
            || !a.active
            || a.pending.is_some()
            || a.sampling
            || a.sampled
                .is_some_and(|at| at.elapsed() < Duration::from_secs(5))
        {
            return;
        }
        a.sampling = true;
        let previous = a.sampled;
        let selected = a.selected;
        let resource = Resource::ALL[selected];
        let processes = Arc::clone(&self.processes);
        let work = cx.background_spawn(async move {
            let agent = Agent::local().map_err(|e| e.to_string())?;
            let top = processes.first().map(|p| (p.name.as_str(), p.pid, p.cpu_pct));
            agent.inspect_dashboard(resource, top).map_err(|e| e.to_string())
        });
        cx.spawn(async move |this, cx| {
            let row = work.await;
            let _ = this.update(cx, |view, cx| {
                let a = &mut view.activity;
                a.sampling = false;
                if a.selected == selected && a.sampled == previous
                    && a.pending.is_none()
                    && a.active
                    && view.module == Module::Activity
                {
                    a.observation = Some(row);
                    a.sampled = Some(Instant::now());
                    cx.notify();
                } else {
                    view.refresh_activity(cx);
                }
            });
        })
        .detach();
    }

    fn apply_selected(&mut self, cx: &mut Context<Self>) {
        let a = &mut self.activity;
        if a.pending.is_some() || !a.active {
            return;
        }
        let selected = a.selected;
        let Some(mut request) = a
            .observation
            .as_ref()
            .and_then(|row| row.as_ref().ok())
            .and_then(|issue| issue.preview.clone())
        else {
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
                a.observation = None;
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
        let a = &mut self.activity;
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
        match a.observation.as_ref() {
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
                    .child(div().text_color(rgb(muted)).child(issue.cause.clone()))
                    .child(issue.effect.clone());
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
                let baseline = *a.initial_free.get_or_insert(free);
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
