//! Canvas chart primitives shared by the dashboard modules.
//!
//! The charts draw a smooth series line over a soft area fill with a
//! dotted grid, axis labels and a live-edge marker, following the same
//! retro-instrument language as the Quick View gauges.

use gpui::{
    canvas, div, point, px, rgb, rgba, Hsla, IntoElement, ParentElement, Path,
    PathBuilder, Pixels, Styled,
};

pub const INK_DIM: u32 = 0xA9B3C3;
pub const GRID: u32 = 0x3A4152;

pub fn series_color(index: usize) -> u32 {
    const PALETTE: [u32; 8] = [
        0x91D9A9, 0x8FC6FF, 0xBCA6FF, 0xF4B77C, 0xDBCD97, 0x7FD8D4, 0xFF9AA2, 0xC3E88D,
    ];
    PALETTE[index % PALETTE.len()]
}

/// Maps samples into plot points. Returns (x, y) pairs in element-local
/// pixel coordinates with a small vertical padding, ready for path building.
pub fn plot_points(values: &[f64], width: f32, height: f32, max: f64) -> Vec<(f32, f32)> {
    let height = height.max(2.0);
    let pad = height * 0.10;
    let span = (height - pad * 2.0).max(1.0);
    let count = values.len();
    if count == 0 {
        return Vec::new();
    }
    let step_x = if count == 1 { 0.0 } else { width / (count - 1) as f32 };
    values
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let fraction = if max > 0.0 {
                (value.max(0.0) / max).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let x = (index as f32 * step_x).min(width);
            let y = height - pad - (fraction as f32 * span);
            (x, y)
        })
        .collect()
}

/// Smooth (Catmull-Rom) path through the given points.
fn smooth_path(points: &[(f32, f32)], offset: (f32, f32)) -> PathBuilder {
    let mut builder = PathBuilder::stroke(px(1.5));
    if points.is_empty() {
        return builder;
    }
    let at = |(x, y): &(f32, f32)| point(px(offset.0 + x), px(offset.1 + *y));
    builder.move_to(at(&points[0]));
    if points.len() == 1 {
        return builder;
    }
    for i in 0..points.len() - 1 {
        let p0 = points[i.saturating_sub(1)];
        let p1 = points[i];
        let p2 = points[i + 1];
        let p3 = points[(i + 2).min(points.len() - 1)];
        let steps = 8;
        for step in 1..=steps {
            let t = step as f32 / steps as f32;
            let t2 = t * t;
            let t3 = t2 * t;
            let x = 0.5
                * ((2.0 * p1.0)
                    + (-p0.0 + p2.0) * t
                    + (2.0 * p0.0 - 5.0 * p1.0 + 4.0 * p2.0 - p3.0) * t2
                    + (-p0.0 + 3.0 * p1.0 - 3.0 * p2.0 + p3.0) * t3);
            let y = 0.5
                * ((2.0 * p1.1)
                    + (-p0.1 + p2.1) * t
                    + (2.0 * p0.1 - 5.0 * p1.1 + 4.0 * p2.1 - p3.1) * t2
                    + (-p0.1 + 3.0 * p1.1 - 3.0 * p2.1 + p3.1) * t3);
            builder.line_to(point(px(offset.0 + x), px(offset.1 + y)));
        }
    }
    builder
}

fn dotted_grid_paths(width: f32, height: f32, offset: (f32, f32), rows: usize) -> Vec<Path<Pixels>> {
    let mut paths = Vec::new();
    if rows < 2 || height < 8.0 {
        return paths;
    }
    for row in 1..rows {
        let y = offset.1 + height * row as f32 / rows as f32;
        let mut builder = PathBuilder::stroke(px(0.8));
        let mut x = 0.0;
        while x < width {
            builder.move_to(point(px(offset.0 + x), px(y)));
            builder.line_to(point(px(offset.0 + (x + 3.0).min(width)), px(y)));
            x += 8.0;
        }
        if let Ok(path) = builder.build() {
            paths.push(path);
        }
    }
    paths
}

/// Full area chart: dotted grid, soft area fill, smooth line, live-edge dot
/// and corner labels rendered by the surrounding elements.
pub fn area_chart(
    values: ArcSeries,
    max: f64,
    color: u32,
    width: f32,
    height: f32,
) -> impl IntoElement {
    let element = canvas(
        move |bounds, _, _| {
            let width = f32::from(bounds.size.width);
            let height = f32::from(bounds.size.height);
            let offset = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
            let mut painted: Vec<(Path<Pixels>, Hsla)> = Vec::new();
            for path in dotted_grid_paths(width, height, offset, 4) {
                painted.push((path, rgba(0xFFFFFF14).into()));
            }
            let points = plot_points(&values.0, width, height, max);
            if points.len() >= 2 {
                let mut fill = smooth_path(&points, offset);
                fill.line_to(point(
                    px(offset.0 + points[points.len() - 1].0),
                    px(offset.1 + height),
                ));
                fill.line_to(point(px(offset.0), px(offset.1 + height)));
                fill.close();
                if let Ok(path) = fill.build() {
                    painted.push((path, rgba(0xFFFFFF14).into()));
                }
                let line = smooth_path(&points, offset);
                if let Ok(path) = line.build() {
                    painted.push((path, rgba((color << 8) | 0xD0).into()));
                }
                let (last_x, last_y) = points[points.len() - 1];
                let mut dot = PathBuilder::fill();
                let steps = 24;
                for step in 0..=steps {
                    let angle = step as f32 / steps as f32 * std::f32::consts::TAU;
                    let p = point(
                        px(offset.0 + last_x + 2.2 * angle.cos()),
                        px(offset.1 + last_y + 2.2 * angle.sin()),
                    );
                    if step == 0 {
                        dot.move_to(p);
                    } else {
                        dot.line_to(p);
                    }
                }
                dot.close();
                if let Ok(path) = dot.build() {
                    painted.push((path, rgb(color).into()));
                }
            }
            painted
        },
        move |_, painted, window, _| {
            for (path, color) in painted {
                window.paint_path(path, color);
            }
        },
    );
    element.w(px(width)).h(px(height))
}

/// Thin inline sparkline for list rows; no grid, no fill.
pub fn spark(values: ArcSeries, color: u32, width: f32, height: f32, max: f64) -> impl IntoElement {
    let element = canvas(
        move |bounds, _, _| {
            let width = f32::from(bounds.size.width);
            let height = f32::from(bounds.size.height);
            let offset = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
            let points = plot_points(&values.0, width, height, max);
            let mut painted: Vec<(Path<Pixels>, Hsla)> = Vec::new();
            if points.len() >= 2 {
                let line = smooth_path(&points, offset);
                if let Ok(path) = line.build() {
                    painted.push((path, rgba((color << 8) | 0xC8).into()));
                }
            }
            painted
        },
        move |_, painted, window, _| {
            for (path, color) in painted {
                window.paint_path(path, color);
            }
        },
    );
    element.w(px(width)).h(px(height))
}

/// Horizontal capacity-style bar row used for group aggregates and devices.
pub fn meter_bar(
    fraction: f32,
    color: u32,
    width: f32,
    height: f32,
) -> impl IntoElement {
    div()
        .relative()
        .w(px(width))
        .h(px(height))
        .rounded(px(3.0))
        .bg(rgb(0x2C333F))
        .child(
            div()
                .absolute()
                .left_0()
                .top_0()
                .h_full()
                .w(gpui::relative(fraction.clamp(0.0, 1.0)))
                .rounded(px(3.0))
                .bg(rgb(color)),
        )
}

/// Newtype so the move closures in the canvases can capture an owned series
/// without cloning per frame.
#[derive(Clone, Default)]
pub struct ArcSeries(pub Vec<f64>);

pub fn series_max(values: &[f64], minimum: f64) -> f64 {
    let peak = values.iter().copied().fold(0.0_f64, f64::max);
    (peak * 1.15).max(minimum)
}
