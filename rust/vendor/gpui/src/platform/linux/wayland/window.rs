use std::{
    cell::{Ref, RefCell, RefMut},
    ffi::c_void,
    ptr::NonNull,
    rc::Rc,
    sync::Arc,
    time::Duration,
};
use util::ResultExt;
use crate::platform::linux::render_error::RenderError;

use blade_graphics as gpu;
use collections::HashMap;
use futures::channel::oneshot::Receiver;

use raw_window_handle as rwh;
use wayland_backend::client::ObjectId;
use wayland_client::WEnum;
use wayland_client::{Proxy, protocol::wl_surface};
use wayland_protocols::ext::background_effect::v1::client::ext_background_effect_surface_v1;
use wayland_protocols::wp::viewporter::client::wp_viewport;
use wayland_protocols::xdg::decoration::zv1::client::zxdg_toplevel_decoration_v1;
use wayland_protocols::xdg::shell::client::xdg_surface;
use wayland_protocols::xdg::shell::client::xdg_toplevel::{self};
use wayland_protocols::{
    wp::fractional_scale::v1::client::wp_fractional_scale_v1,
    xdg::shell::client::xdg_toplevel::XdgToplevel,
};
use wayland_protocols_plasma::blur::client::{org_kde_kwin_blur, org_kde_kwin_blur_manager};

use crate::{
    AnyWindowHandle, BackdropSupport, Bounds, Decorations, Globals, GpuSpecs, Modifiers, Output, Pixels,
    PlatformDisplay, PlatformInput, Point, PromptButton, PromptLevel, RequestFrameOptions,
    ResizeEdge, Size, Tiling, WaylandClientStatePtr, WindowAppearance, WindowBackgroundAppearance,
    WindowBounds, WindowControlArea, WindowControls, WindowDecorations, WindowGeometryInteraction,
    WindowParams, px, size,
};
use crate::{
    Capslock,
    platform::{
        PlatformAtlas, PlatformInputHandler, PlatformWindow,
        blade::{BladeContext, BladeRenderer, BladeSurfaceConfig},
        linux::wayland::{display::WaylandDisplay, serial::SerialKind},
    },
};
use crate::{ForegroundExecutor, WindowKind, scene::Scene};

#[derive(Default)]
pub(crate) struct Callbacks {
    request_frame: Option<Box<dyn FnMut(RequestFrameOptions)>>,
    input: Option<Box<dyn FnMut(crate::PlatformInput) -> crate::DispatchEventResult>>,
    active_status_change: Option<Box<dyn FnMut(bool)>>,
    hover_status_change: Option<Box<dyn FnMut(bool)>>,
    resize: Option<Box<dyn FnMut(Size<Pixels>, f32)>>,
    geometry_interaction: Option<Box<dyn FnMut(WindowGeometryInteraction)>>,
    moved: Option<Box<dyn FnMut()>>,
    should_close: Option<Box<dyn FnMut() -> bool>>,
    close: Option<Box<dyn FnOnce()>>,
    appearance_changed: Option<Box<dyn FnMut()>>,
}

struct RawWindow {
    window: *mut c_void,
    display: *mut c_void,
}

impl rwh::HasWindowHandle for RawWindow {
    fn window_handle(&self) -> Result<rwh::WindowHandle<'_>, rwh::HandleError> {
        let window = NonNull::new(self.window).unwrap();
        let handle = rwh::WaylandWindowHandle::new(window);
        Ok(unsafe { rwh::WindowHandle::borrow_raw(handle.into()) })
    }
}
impl rwh::HasDisplayHandle for RawWindow {
    fn display_handle(&self) -> Result<rwh::DisplayHandle<'_>, rwh::HandleError> {
        let display = NonNull::new(self.display).unwrap();
        let handle = rwh::WaylandDisplayHandle::new(display);
        Ok(unsafe { rwh::DisplayHandle::borrow_raw(handle.into()) })
    }
}

#[derive(Debug)]
struct InProgressConfigure {
    size: Option<Size<Pixels>>,
    fullscreen: bool,
    maximized: bool,
    resizing: bool,
    tiling: Tiling,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct BackdropRegion {
    bounds: Bounds<Pixels>,
    radius: Pixels,
}

#[derive(Clone, Debug)]
enum BackdropGeometry {
    Rounded(BackdropRegion),
    Contour(Arc<crate::PaintContour>),
}

impl PartialEq for BackdropGeometry {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Rounded(a), Self::Rounded(b)) => a == b,
            (Self::Contour(a), Self::Contour(b)) => Arc::ptr_eq(a, b) || backdrop_contours_equal(a, b),
            _ => false,
        }
    }
}

fn backdrop_contours_equal(a: &crate::PaintContour, b: &crate::PaintContour) -> bool {
    std::ptr::eq(a, b) || (
        a.bounds() == b.bounds() && a.analytic() == b.analytic()
        && a.segments() == b.segments() && a.points() == b.points()
        && a.holes().len() == b.holes().len()
        && a.holes().iter().zip(b.holes()).all(|(a, b)| backdrop_contours_equal(a, b))
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BackdropProtocol {
    Ext,
    Kde,
}

fn backdrop_protocol(ext: bool, blur: bool, kde: bool) -> Option<BackdropProtocol> {
    // An advertised official manager's capability is authoritative. Do not
    // bypass a compositor disabling blur by falling back to its KDE interface.
    if ext {
        blur.then_some(BackdropProtocol::Ext)
    } else {
        kde.then_some(BackdropProtocol::Kde)
    }
}

#[derive(Debug, PartialEq)]
enum BackdropUpdate {
    Remove(BackdropSupport),
    Unchanged,
    Apply(BackdropGeometry, BackdropProtocol),
}

fn backdrop_update(
    requested: Option<&BackdropGeometry>,
    applied: Option<&(BackdropGeometry, BackdropProtocol)>,
    protocol: Option<BackdropProtocol>,
) -> BackdropUpdate {
    let Some((region, producer)) = requested.zip(protocol) else {
        return BackdropUpdate::Remove(if protocol.is_some() {
            BackdropSupport::Accepted
        } else {
            BackdropSupport::Unsupported
        });
    };
    if applied.is_some_and(|(previous, protocol)| previous == region && *protocol == producer) {
        BackdropUpdate::Unchanged
    } else {
        BackdropUpdate::Apply(region.clone(), producer)
    }
}

enum NativeBackdrop {
    Ext(ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1),
    Kde {
        effect: org_kde_kwin_blur::OrgKdeKwinBlur,
        manager: org_kde_kwin_blur_manager::OrgKdeKwinBlurManager,
    },
}

impl NativeBackdrop {
    fn remove(self, surface: &wl_surface::WlSurface) {
        match self {
            Self::Ext(effect) => effect.destroy(),
            Self::Kde { effect, manager } => {
                manager.unset(surface);
                effect.release();
            }
        }
    }
}

/// Emit integer cells wholly inside the rounded contour, never expanding
/// blur into antialiased corners or transparent surface margins. Adjacent
/// equal scanlines are coalesced without allocating a rectangle list.
fn backdrop_rectangles(region: BackdropRegion, mut add: impl FnMut([i32; 4])) -> bool {
    let left = region.bounds.origin.x.0 as f64;
    let top = region.bounds.origin.y.0 as f64;
    let right = left + region.bounds.size.width.0 as f64;
    let bottom = top + region.bounds.size.height.0 as f64;
    let radius = region.radius.0 as f64;
    let mut y = top.ceil() as i32;
    let end = bottom.floor() as i32;
    let mut pending: Option<[i32; 4]> = None;
    let mut nonempty = false;
    while y < end {
        let dy = (top + radius - y as f64)
            .max(y as f64 + 1.0 - (bottom - radius))
            .max(0.0);
        let inset = radius - (radius * radius - dy * dy).max(0.0).sqrt();
        let x = (left + inset).ceil() as i32;
        let width = (right - inset).floor() as i32 - x;
        let height = if dy == 0.0 {
            ((bottom - radius).floor() as i32 - y).max(1).min(end - y)
        } else {
            1
        };
        if width > 0 {
            nonempty = true;
            if let Some(previous) = pending.as_mut()
                && previous[0] == x && previous[2] == width
                && previous[1] + previous[3] == y
            {
                previous[3] += height;
            } else {
                if let Some(previous) = pending.take() {
                    add(previous);
                }
                pending = Some([x, y, width, height]);
            }
        } else if let Some(previous) = pending.take() {
            add(previous);
        }
        y += height;
    }
    if let Some(previous) = pending {
        add(previous);
    }
    nonempty
}

fn emit_backdrop_span(
    left: f64,
    right: f64,
    y: i32,
    pending: &mut Option<[i32; 4]>,
    add: &mut impl FnMut([i32; 4]),
) -> bool {
    if right <= left {
        return false;
    }
    let x = left.ceil() as i32;
    let width = right.floor() as i32 - x;
    if width <= 0 {
        return false;
    }
    if let Some(previous) = pending.as_mut()
        && previous[0] == x && previous[2] == width && previous[1] + previous[3] == y
    {
        previous[3] += 1;
    } else {
        if let Some(previous) = pending.take() {
            add(previous);
        }
        *pending = Some([x, y, width, 1]);
    }
    true
}

/// Bracket the left boundary of the actual analytic shader mask. Its reference
/// outlines and their normal offsets are convex and symmetric. `inside` stays
/// inside the supplied threshold; `outside` conservatively encloses holes.
fn analytic_backdrop_left(
    outline: &crate::contour::analytic::ScaledAnalytic,
    y: f32,
    threshold: f32,
) -> Option<(f32, f32)> {
    let mut inside = outline.origin[0] + outline.size[0] / 2.0;
    if outline.sdf([inside, y]) > threshold {
        return None;
    }
    let mut outside = outline.origin[0] - outline.level.abs() - threshold.abs() - 1.0;
    for _ in 0..32 {
        let middle = outside + (inside - outside) / 2.0;
        if outline.sdf([middle, y]) <= threshold {
            inside = middle;
        } else {
            outside = middle;
        }
    }
    Some((outside, inside))
}

fn analytic_backdrop_rectangles(
    contour: &crate::PaintContour,
    add: &mut impl FnMut([i32; 4]),
) -> bool {
    let outline = contour.analytic().unwrap().scaled(1.0);
    let bounds = contour.bounds();
    let center_x = outline.origin[0] + outline.size[0] / 2.0;
    let guard = (bounds.right().0.abs().max(bounds.bottom().0.abs()) * f32::EPSILON * 16.0)
        .max(0.0001);
    let holes: [Option<crate::contour::analytic::ScaledAnalytic>; 4] =
        std::array::from_fn(|index| contour.holes().get(index)
            .map(|hole| hole.analytic().unwrap().scaled(1.0)));
    let mut pending = None;
    let mut nonempty = false;
    for y in bounds.top().0.ceil() as i32..bounds.bottom().0.floor() as i32 {
        let Some((_, a)) = analytic_backdrop_left(&outline, y as f32, -guard) else {
            continue;
        };
        let Some((_, b)) = analytic_backdrop_left(&outline, y as f32 + 1.0, -guard) else {
            continue;
        };
        // All four cell corners are inside this convex mask, hence the entire
        // cell is inside. This uses Crown/compression/erosion as actually painted,
        // not a circular approximation of its radius or its topology samples.
        let mut left = (a.max(b) as f64).max(bounds.left().0 as f64);
        let right = ((2.0 * center_x - a.max(b)) as f64).min(bounds.right().0 as f64);
        let mut excluded = [[0.0_f64; 2]; 4];
        let mut count = 0;
        for hole in holes.iter().flatten() {
            let center_y = hole.origin[1] + hole.size[1] / 2.0;
            let nearest_y = center_y.clamp(y as f32, y as f32 + 1.0);
            if let Some((outside, _)) = analytic_backdrop_left(hole, nearest_y, guard) {
                let center = hole.origin[0] + hole.size[0] / 2.0;
                excluded[count] = [outside as f64, (2.0 * center - outside) as f64];
                count += 1;
            }
        }
        excluded[..count].sort_by(|a, b| a[0].total_cmp(&b[0]));
        for [start, end] in &excluded[..count] {
            nonempty |= emit_backdrop_span(left, right.min(*start), y, &mut pending, add);
            left = left.max(*end);
        }
        nonempty |= emit_backdrop_span(left, right, y, &mut pending, add);
    }
    if let Some(previous) = pending {
        add(previous);
    }
    nonempty
}

type BackdropCurve = [[f64; 2]; 4];

fn visit_backdrop_curves(contour: &crate::PaintContour, visit: &mut impl FnMut(BackdropCurve)) {
    let coords = |p: Point<Pixels>| [p.x.0 as f64, p.y.0 as f64];
    let start = coords(contour.points()[0]);
    let mut current = start;
    if let Some(segments) = contour.segments() {
        for segment in segments {
            match *segment {
                crate::ContourSegment::LineTo(to) => {
                    let to = coords(to);
                    visit([current, current, to, to]);
                    current = to;
                }
                crate::ContourSegment::CubicTo(a, b, to) => {
                    let to = coords(to);
                    visit([current, coords(a), coords(b), to]);
                    current = to;
                }
            }
        }
    } else {
        for to in &contour.points()[1..] {
            let to = coords(*to);
            visit([current, current, to, to]);
            current = to;
        }
    }
    visit([current, current, start, start]);
    for hole in contour.holes() {
        visit_backdrop_curves(hole, visit);
    }
}

/// A Bézier lies within its control hull. Recursively exclude every horizontal
/// interval whose hull can touch this whole unit-height strip. The subdivision
/// cutoff only makes the mask more conservative; it cannot admit outside cells.
fn backdrop_curve_boundary(
    curve: BackdropCurve,
    y: f64,
    depth: u8,
    excluded: &mut Vec<[f64; 2]>,
) {
    let minimum: [f64; 2] = std::array::from_fn(|axis|
        curve.iter().map(|p| p[axis]).fold(f64::INFINITY, f64::min));
    let maximum: [f64; 2] = std::array::from_fn(|axis|
        curve.iter().map(|p| p[axis]).fold(f64::NEG_INFINITY, f64::max));
    let guard = maximum.iter().chain(minimum.iter())
        .fold(1.0_f64, |value, coordinate| value.max(coordinate.abs()))
        * f64::EPSILON * 64.0 + 1e-9;
    if maximum[1] + guard < y || minimum[1] - guard > y + 1.0 {
        return;
    }
    if depth == 32 || maximum[0] - minimum[0] <= 1.0 / 64.0
        || maximum[1] - minimum[1] <= 1.0 / 64.0
    {
        excluded.push([minimum[0] - guard, maximum[0] + guard]);
        return;
    }
    let midpoint = |a: [f64; 2], b: [f64; 2]| [(a[0] + b[0]) / 2.0, (a[1] + b[1]) / 2.0];
    let a = midpoint(curve[0], curve[1]);
    let b = midpoint(curve[1], curve[2]);
    let c = midpoint(curve[2], curve[3]);
    let d = midpoint(a, b);
    let e = midpoint(b, c);
    let f = midpoint(d, e);
    backdrop_curve_boundary([curve[0], a, d, f], y, depth + 1, excluded);
    backdrop_curve_boundary([f, e, c, curve[3]], y, depth + 1, excluded);
}

fn backdrop_curve_value(curve: BackdropCurve, t: f64) -> [f64; 2] {
    let u = 1.0 - t;
    std::array::from_fn(|axis| u * u * u * curve[0][axis]
        + 3.0 * u * u * t * curve[1][axis]
        + 3.0 * u * t * t * curve[2][axis] + t * t * t * curve[3][axis])
}

/// Original cubic ray crossings, split at its exact derivative roots. Fixed
/// scratch storage avoids a heap allocation for each curve/row membership test.
fn backdrop_curve_crossings(curve: BackdropCurve, y: f64, crossings: &mut Vec<f64>) {
    let [a, b, c, d] = curve.map(|p| p[1]);
    let qa = 3.0 * (-a + 3.0 * b - 3.0 * c + d);
    let qb = 6.0 * (a - 2.0 * b + c);
    let qc = 3.0 * (b - a);
    let mut splits = [0.0, 1.0, 0.0, 0.0];
    let mut count = 2;
    let mut split = |t: f64| {
        if t > 0.0 && t < 1.0 {
            splits[count] = t;
            count += 1;
        }
    };
    if qa == 0.0 {
        if qb != 0.0 {
            split(-qc / qb);
        }
    } else {
        let discriminant = qb * qb - 4.0 * qa * qc;
        if discriminant >= 0.0 {
            let root = discriminant.sqrt();
            split((-qb - root) / (2.0 * qa));
            split((-qb + root) / (2.0 * qa));
        }
    }
    splits[..count].sort_by(f64::total_cmp);
    for range in splits[..count].windows(2) {
        let (mut lo, mut hi) = (range[0], range[1]);
        let left = backdrop_curve_value(curve, lo)[1];
        let right = backdrop_curve_value(curve, hi)[1];
        if (left > y) == (right > y) {
            continue;
        }
        let increasing = right > left;
        for _ in 0..48 {
            let middle = (lo + hi) / 2.0;
            if (backdrop_curve_value(curve, middle)[1] < y) == increasing {
                lo = middle;
            } else {
                hi = middle;
            }
        }
        crossings.push(backdrop_curve_value(curve, (lo + hi) / 2.0)[0]);
    }
}

fn contour_backdrop_rectangles(
    contour: &crate::PaintContour,
    add: &mut impl FnMut([i32; 4]),
) -> bool {
    if contour.is_analytic() {
        return analytic_backdrop_rectangles(contour, add);
    }
    let bounds = contour.bounds();
    let right = bounds.right().0 as f64;
    let mut excluded = Vec::new();
    let mut crossings = Vec::new();
    let mut pending = None;
    let mut nonempty = false;
    for y in bounds.top().0.ceil() as i32..bounds.bottom().0.floor() as i32 {
        excluded.clear();
        crossings.clear();
        visit_backdrop_curves(contour, &mut |curve| {
            backdrop_curve_boundary(curve, y as f64, 0, &mut excluded);
            backdrop_curve_crossings(curve, y as f64 + 0.5, &mut crossings);
        });
        excluded.sort_by(|a, b| a[0].total_cmp(&b[0]));
        let mut left = bounds.left().0 as f64;
        let mut gap = |left: f64, right: f64| {
            let x0 = left.ceil();
            let x1 = right.floor();
            if x1 > x0 && crossings.iter().filter(|x| **x > (x0 + x1) / 2.0).count() % 2 == 1 {
                nonempty |= emit_backdrop_span(left, right, y, &mut pending, add);
            }
        };
        for [start, end] in &excluded {
            gap(left, right.min(*start));
            left = left.max(*end);
        }
        gap(left, right);
    }
    if let Some(previous) = pending {
        add(previous);
    }
    nonempty
}

pub struct WaylandWindowState {
    registered: bool,
    fractional_scale: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
    xdg_surface: xdg_surface::XdgSurface,
    acknowledged_first_configure: bool,
    /// A buffer has been requested. Hyprland does not complete a frame
    /// callback until one is attached, so the first present cannot wait for it.
    presented: bool,
    /// Frame pacing: the compositor is only asked for a frame callback while
    /// there is something to draw. An idle window sleeps instead of waking on
    /// every display refresh; the invalidator's waker resumes it.
    drew_this_frame: bool,
    wake_requested: bool,
    idle_frames: u8,
    frames_paused: bool,
    /// A parked window keeps its last buffer. Frame callbacks stay stopped
    /// until the hold clears, even if a timer marks the window dirty.
    retained_hold: bool,
    pub surface: wl_surface::WlSurface,
    decoration: Option<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1>,
    app_id: Option<String>,
    appearance: WindowAppearance,
    backdrop: Option<NativeBackdrop>,
    backdrop_geometry: Option<BackdropGeometry>,
    backdrop_applied: Option<(BackdropGeometry, BackdropProtocol)>,
    backdrop_disconnected: bool,
    toplevel: xdg_toplevel::XdgToplevel,
    viewport: Option<wp_viewport::WpViewport>,
    outputs: HashMap<ObjectId, Output>,
    display: Option<(ObjectId, Output)>,
    globals: Globals,
    renderer: BladeRenderer,
    render_error: RenderError,
    bounds: Bounds<Pixels>,
    scale: f32,
    buffer_scale: i32,
    surface_geometry_dirty: bool,
    input_bounds: Option<Bounds<Pixels>>,
    input_bounds_dirty: bool,
    input_handler: Option<PlatformInputHandler>,
    decorations: WindowDecorations,
    background_appearance: WindowBackgroundAppearance,
    fullscreen: bool,
    maximized: bool,
    tiling: Tiling,
    window_bounds: Bounds<Pixels>,
    client: WaylandClientStatePtr,
    handle: AnyWindowHandle,
    active: bool,
    hovered: bool,
    in_progress_configure: Option<InProgressConfigure>,
    resize_throttle: bool,
    native_resizing: Option<bool>,
    placement: crate::platform::window_placement::DeferredPlacement,
    in_progress_window_controls: Option<WindowControls>,
    window_controls: WindowControls,
    client_inset: Option<Pixels>,
    minimum_frame_request: Option<Size<Pixels>>,
    minimum_native_decoration: Option<WindowDecorations>,
    minimum_error: Option<String>,
    minimum_dirty: bool,
    minimum_last_sent: Option<[i32; 2]>,
    use_programmatic_size_hint: bool,
    programmatic_size_hint: Option<(u64, [i32; 2])>,
}

const IDLE_FRAMES_BEFORE_PAUSE: u8 = 2;

#[derive(Clone)]
pub struct WaylandWindowStatePtr {
    state: Rc<RefCell<WaylandWindowState>>,
    callbacks: Rc<RefCell<Callbacks>>,
}

impl WaylandWindowState {
    pub(crate) fn new(
        handle: AnyWindowHandle,
        surface: wl_surface::WlSurface,
        xdg_surface: xdg_surface::XdgSurface,
        toplevel: xdg_toplevel::XdgToplevel,
        decoration: Option<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1>,
        appearance: WindowAppearance,
        viewport: Option<wp_viewport::WpViewport>,
        fractional_scale: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
        client: WaylandClientStatePtr,
        globals: Globals,
        gpu_context: &BladeContext,
        options: WindowParams,
    ) -> anyhow::Result<Self> {
        let renderer = {
            let raw_window = RawWindow {
                window: surface.id().as_ptr().cast::<c_void>(),
                display: surface
                    .backend()
                    .upgrade()
                    .unwrap()
                    .display_ptr()
                    .cast::<c_void>(),
            };
            let config = BladeSurfaceConfig {
                can_scale: viewport.is_some(),
                size: gpu::Extent {
                    width: options.bounds.size.width.0 as u32,
                    height: options.bounds.size.height.0 as u32,
                    depth: 1,
                },
                transparent: true,
            };
            BladeRenderer::new(gpu_context, &raw_window, config)?
        };
        let render_error = RenderError::new(surface.id().protocol_id());

        let minimum_native_decoration = decoration.is_none().then_some(WindowDecorations::Client);
        Ok(Self {
            registered: false,
            fractional_scale,
            xdg_surface,
            acknowledged_first_configure: false,
            presented: false,
            drew_this_frame: false,
            wake_requested: false,
            idle_frames: 0,
            frames_paused: false,
            retained_hold: false,
            surface,
            decoration,
            app_id: None,
            backdrop: None,
            backdrop_geometry: None,
            backdrop_applied: None,
            backdrop_disconnected: false,
            toplevel,
            viewport,
            globals,
            outputs: HashMap::default(),
            display: None,
            renderer,
            render_error,
            bounds: options.bounds,
            scale: 1.0,
            buffer_scale: 1,
            surface_geometry_dirty: true,
            input_bounds: None,
            input_bounds_dirty: false,
            input_handler: None,
            decorations: WindowDecorations::Client,
            background_appearance: WindowBackgroundAppearance::Opaque,
            fullscreen: false,
            maximized: false,
            tiling: Tiling::default(),
            window_bounds: options.bounds,
            in_progress_configure: None,
            resize_throttle: false,
            native_resizing: None,
            placement: Default::default(),
            client,
            appearance,
            handle,
            active: false,
            hovered: false,
            in_progress_window_controls: None,
            window_controls: WindowControls::default(),
            client_inset: None,
            minimum_frame_request: None,
            minimum_native_decoration,
            minimum_error: None,
            minimum_dirty: false,
            minimum_last_sent: None,
            use_programmatic_size_hint: std::env::var_os("OUROS_GPUI_WAYLAND_RESIZE_HINT").as_deref()
                == Some(std::ffi::OsStr::new("1")),
            programmatic_size_hint: None,
        })
    }

    fn backdrop_protocol(&self) -> Option<BackdropProtocol> {
        if self.backdrop_disconnected
            || !self.surface.is_alive()
            || self.surface.backend().upgrade().is_none_or(|backend| backend.last_error().is_some())
        {
            return None;
        }
        let globals = self.globals.backdrop.borrow();
        backdrop_protocol(
            globals.ext.is_some(),
            globals.blur,
            globals.kde.is_some(),
        )
    }

    fn remove_backdrop(&mut self) {
        if let Some(effect) = self.backdrop.take() {
            effect.remove(&self.surface);
        }
        self.backdrop_applied = None;
    }

    fn sync_backdrop(&mut self) -> BackdropSupport {
        let (region, protocol) = match backdrop_update(
            self.backdrop_geometry.as_ref(), self.backdrop_applied.as_ref(), self.backdrop_protocol(),
        ) {
            BackdropUpdate::Remove(support) => {
                self.remove_backdrop();
                return support;
            }
            BackdropUpdate::Unchanged => return BackdropSupport::Accepted,
            BackdropUpdate::Apply(region, protocol) => (region, protocol),
        };
        if self.backdrop_applied.as_ref().is_some_and(|(_, previous)| *previous != protocol) {
            self.remove_backdrop();
        }
        let native_region = self.globals.compositor.create_region(&self.globals.qh, ());
        let mut add = |[x, y, width, height]: [i32; 4]| native_region.add(x, y, width, height);
        let nonempty = match &region {
            BackdropGeometry::Rounded(region) => backdrop_rectangles(*region, &mut add),
            BackdropGeometry::Contour(contour) => contour_backdrop_rectangles(contour, &mut add),
        };
        if nonempty {
            if self.backdrop.is_none() {
                let globals = self.globals.backdrop.borrow();
                self.backdrop = Some(match protocol {
                    BackdropProtocol::Ext => NativeBackdrop::Ext(
                        globals.ext.as_ref().unwrap().1.get_background_effect(
                            &self.surface, &self.globals.qh, (),
                        ),
                    ),
                    BackdropProtocol::Kde => {
                        let manager = &globals.kde.as_ref().unwrap().1;
                        NativeBackdrop::Kde {
                            effect: manager.create(&self.surface, &self.globals.qh, ()),
                            manager: manager.clone(),
                        }
                    }
                });
            }
            match self.backdrop.as_ref().unwrap() {
                NativeBackdrop::Ext(effect) => effect.set_blur_region(Some(&native_region)),
                NativeBackdrop::Kde { effect, .. } => {
                    effect.set_region(Some(&native_region));
                    effect.commit();
                }
            }
        } else {
            // KDE interprets an empty region as the whole surface. Removing the
            // object is the only safe representation of a subpixel/empty contour.
            self.remove_backdrop();
        }
        native_region.destroy();
        self.backdrop_applied = Some((region, protocol));
        // Both producers affect only compositor background content. The sharp
        // foreground swapchain and all geometry/input/opaque regions are untouched.
        BackdropSupport::Accepted
    }

    pub fn is_transparent(&self) -> bool {
        self.decorations == WindowDecorations::Client
            || self.background_appearance != WindowBackgroundAppearance::Opaque
    }

    pub fn primary_output_scale(&mut self) -> i32 {
        let mut scale = 1;
        let mut current_output = self.display.take();
        for (id, output) in self.outputs.iter() {
            if let Some((_, output_data)) = &current_output {
                if output.scale > output_data.scale {
                    current_output = Some((id.clone(), output.clone()));
                }
            } else {
                current_output = Some((id.clone(), output.clone()));
            }
            scale = scale.max(output.scale);
        }
        self.display = current_output;
        scale
    }

    pub fn inset(&self) -> Pixels {
        match self.decorations {
            WindowDecorations::Server => px(0.0),
            WindowDecorations::Client => self.client_inset.unwrap_or(px(0.0)),
        }
    }
}

pub(crate) struct WaylandWindow(pub WaylandWindowStatePtr, crate::NativeWindowCleanup);
pub enum ImeInput {
    InsertText(String),
    SetMarkedText(String),
    UnmarkText,
    DeleteText,
}

impl Drop for WaylandWindow {
    fn drop(&mut self) {
        self.1.before_destroy();
        let mut state = self.0.state.borrow_mut();
        state.placement.close();
        let surface_id = state.surface.id();
        let client = state.client.clone();

        state.renderer.destroy();
        if let Some(fractional_scale) = &state.fractional_scale {
            fractional_scale.destroy();
        }
        if let Some(decoration) = &state.decoration {
            decoration.destroy();
        }
        state.remove_backdrop();
        state.toplevel.destroy();
        if let Some(viewport) = &state.viewport {
            viewport.destroy();
        }
        state.xdg_surface.destroy();
        state.surface.destroy();

        // A failed constructor has never entered the client map. Its Drop
        // must neither remove a nonexistent entry nor reenter the borrowed client.
        if state.registered {
            let state_ptr = self.0.clone();
            state
                .globals
                .executor
                .spawn(async move {
                    state_ptr.close();
                    client.drop_window(&surface_id)
                })
                .detach();
        }
        drop(state);
    }
}

impl WaylandWindow {
    fn borrow(&self) -> Ref<'_, WaylandWindowState> {
        self.0.state.borrow()
    }

    fn borrow_mut(&self) -> RefMut<'_, WaylandWindowState> {
        self.0.state.borrow_mut()
    }

    pub fn new(
        handle: AnyWindowHandle,
        globals: Globals,
        gpu_context: &BladeContext,
        client: WaylandClientStatePtr,
        params: WindowParams,
        appearance: WindowAppearance,
        parent: Option<XdgToplevel>,
    ) -> anyhow::Result<(Self, ObjectId)> {
        let native_initializer = params.native_initializer.clone();
        let surface = globals.compositor.create_surface(&globals.qh, ());
        let xdg_surface = globals
            .wm_base
            .get_xdg_surface(&surface, &globals.qh, surface.id());
        let toplevel = xdg_surface.get_toplevel(&globals.qh, surface.id());

        if params.kind == WindowKind::Floating {
            toplevel.set_parent(parent.as_ref());
        }

        if let Some(size) = params.window_min_size {
            toplevel.set_min_size(size.width.0 as i32, size.height.0 as i32);
        }

        let fractional_scale = globals
            .fractional_scale_manager
            .as_ref()
            .map(|manager| manager.get_fractional_scale(&surface, &globals.qh, surface.id()));

        // Attempt to set up window decorations based on the requested configuration
        let decoration = globals
            .decoration_manager
            .as_ref()
            .map(|decoration_manager| {
                decoration_manager.get_toplevel_decoration(&toplevel, &globals.qh, surface.id())
            });

        let viewport = globals
            .viewporter
            .as_ref()
            .map(|viewporter| viewporter.get_viewport(&surface, &globals.qh, ()));

        let window_state = match WaylandWindowState::new(
            handle,
            surface.clone(),
            xdg_surface.clone(),
            toplevel.clone(),
            decoration.clone(),
            appearance,
            viewport.clone(),
            fractional_scale.clone(),
            client,
            globals,
            gpu_context,
            params,
        ) {
            Ok(state) => state,
            Err(error) => {
                if let Some(scale) = fractional_scale {
                    scale.destroy();
                }
                if let Some(decoration) = decoration {
                    decoration.destroy();
                }
                toplevel.destroy();
                if let Some(viewport) = viewport {
                    viewport.destroy();
                }
                xdg_surface.destroy();
                surface.destroy();
                return Err(error);
            }
        };
        let this = Self(
            WaylandWindowStatePtr {
                state: Rc::new(RefCell::new(window_state)),
                callbacks: Rc::new(RefCell::new(Callbacks::default())),
            },
            crate::NativeWindowCleanup::new(handle.window_id(), native_initializer.clone()),
        );
        let mut native_initialization =
            crate::NativeWindowInitializerGuard::new(handle.window_id(), native_initializer);
        native_initialization.initialize(&this)?;

        // Kick things off
        surface.commit();

        native_initialization.commit();
        Ok((this, surface.id()))
    }

    pub(crate) fn mark_registered(&self) {
        self.0.state.borrow_mut().registered = true;
    }
}

impl WaylandWindowStatePtr {
    pub(super) fn disconnect_backdrop(&self) {
        let mut state = self.state.borrow_mut();
        state.backdrop_disconnected = true;
        state.backdrop_geometry = None;
        state.remove_backdrop();
    }

    pub(super) fn backdrop_support_changed(&self) {
        let mut state = self.state.borrow_mut();
        state.sync_backdrop();
        // Capability loss also needs the consumer to repaint its opaque
        // fallback, even if this window's retained scene was previously idle.
        let this = self.clone();
        state.globals.executor.spawn(async move {
            this.deliver_frame(true);
        }).detach();
    }

    pub fn handle(&self) -> AnyWindowHandle {
        self.state.borrow().handle
    }

    pub fn surface(&self) -> wl_surface::WlSurface {
        self.state.borrow().surface.clone()
    }

    pub fn toplevel(&self) -> xdg_toplevel::XdgToplevel {
        self.state.borrow().toplevel.clone()
    }

    pub fn ptr_eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.state, &other.state)
    }

    pub fn frame(&self) {
        let first_present = {
            let mut state = self.state.borrow_mut();
            state.resize_throttle = false;
            state.frames_paused = false;
            state.drew_this_frame = false;
            state.wake_requested = false;
            !state.presented
        };
        // Present after this Wayland dispatch flushes. Acquiring a swapchain
        // image inside the configure callback deadlocks: the compositor will
        // not release an image until it sees the flushed configure, and this
        // thread cannot flush while it is blocked in the acquire.
        let this = self.clone();
        let executor = self.state.borrow().globals.executor.clone();
        executor
            .spawn(async move {
                this.deliver_frame(first_present);
            })
            .detach();
    }

    fn deliver_frame(&self, first_present: bool) {
        // The configure that queued this present is still buffered until the
        // connection flushes. Acquire waits on the compositor, so flush first.
        if let Some(backend) = self.state.borrow().surface.backend().upgrade() {
            backend.flush().log_err();
        }
        // Drop the callback borrow before the draw. The present path borrows
        // window state, and holding this RefCell across that call panics.
        let mut fun = {
            let mut cb = self.callbacks.borrow_mut();
            cb.request_frame.take()
        };
        if let Some(fun) = fun.as_mut() {
            fun(RequestFrameOptions {
                require_presentation: first_present,
                force_render: first_present,
            });
        }
        if let Some(fun) = fun {
            self.callbacks.borrow_mut().request_frame = Some(fun);
        }
        if self.state.borrow().render_error.is_pending() {
            self.state.borrow_mut().frames_paused = true;
            return;
        }
        // Before the first real buffer there is no compositor frame callback
        // to wait for. Never map an empty substitute for a preparing scene:
        // wait until its contour/input/native owner actually invalidates.
        if !self.state.borrow().presented {
            let mut state = self.state.borrow_mut();
            let wake_requested = state.wake_requested;
            state.frames_paused = true;
            drop(state);
            if wake_requested {
                self.frame();
            }
            return;
        }
        // Ask for the next frame callback only while frames are doing work.
        // A couple of idle frames are allowed so a draw scheduled late in this
        // one still lands; after that the window sleeps until woken.
        let mut state = self.state.borrow_mut();
        let busy = !state.retained_hold
            && (first_present || state.drew_this_frame || state.wake_requested || !state.presented);
        state.idle_frames = if busy { 0 } else { state.idle_frames.saturating_add(1) };
        if state.retained_hold {
            state.frames_paused = true;
            state.idle_frames = IDLE_FRAMES_BEFORE_PAUSE;
        } else if state.idle_frames < IDLE_FRAMES_BEFORE_PAUSE {
            state.surface.frame(&state.globals.qh, state.surface.id());
        } else {
            state.frames_paused = true;
        }
        // Commit even when GPUI skipped an idle draw. Otherwise a later
        // configure can resize the compositor's window while its content
        // remains stranded on the previous viewport.
        state.surface.commit();
    }

    /// Resume frame callbacks after a pause. Called whenever GPUI has
    /// something for the next frame; outside a pause it only marks the
    /// current frame busy.
    fn resume_frames(
        weak: &std::rc::Weak<RefCell<WaylandWindowState>>,
        callbacks: &std::rc::Weak<RefCell<Callbacks>>,
        executor: &ForegroundExecutor,
    ) {
        let Some(window_state) = weak.upgrade() else { return };
        let Ok(mut state) = window_state.try_borrow_mut() else {
            // Mid-dispatch borrow: resume once the current work unwinds.
            let (weak, callbacks, retry) = (weak.clone(), callbacks.clone(), executor.clone());
            executor.spawn(async move { Self::resume_frames(&weak, &callbacks, &retry) }).detach();
            return;
        };
        state.wake_requested = true;
        if state.retained_hold {
            return;
        }
        if state.frames_paused {
            if !state.presented {
                if state.acknowledged_first_configure
                    && let Some(callbacks) = callbacks.upgrade()
                {
                    drop(state);
                    Self { state: window_state, callbacks }.frame();
                }
                return;
            }
            state.frames_paused = false;
            state.idle_frames = 0;
            state.surface.frame(&state.globals.qh, state.surface.id());
            state.surface.commit();
            if let Some(backend) = state.surface.backend().upgrade() {
                backend.flush().log_err();
            }
        }
    }

    pub fn handle_xdg_surface_event(&self, event: xdg_surface::Event) {
        if let xdg_surface::Event::Configure { serial } = event {
            {
                let mut state = self.state.borrow_mut();
                if let Some(window_controls) = state.in_progress_window_controls.take() {
                    state.window_controls = window_controls;

                    drop(state);
                    let mut callbacks = self.callbacks.borrow_mut();
                    if let Some(appearance_changed) = callbacks.appearance_changed.as_mut() {
                        appearance_changed();
                    }
                }
            }
            {
                let mut state = self.state.borrow_mut();

                if let Some(mut configure) = state.in_progress_configure.take() {
                    // Apply protocol ownership before throttling or dispatching
                    // bounds observers. A short native drag may have no new size.
                    let event = crate::platform::window_placement::configure_resize_transition(
                        &mut state.native_resizing,
                        configure.resizing,
                    );
                    if matches!(event, Some(WindowGeometryInteraction::Began { .. })) {
                        state.placement.invalidate().log_err();
                    }
                    if let Some(event @ WindowGeometryInteraction::Began { .. }) = event {
                        drop(state);
                        self.deliver_geometry_interaction(event);
                        state = self.state.borrow_mut();
                        if !state.placement.is_open() {
                            return;
                        }
                    }
                    let got_unmaximized = state.maximized && !configure.maximized;
                    state.fullscreen = configure.fullscreen;
                    state.maximized = configure.maximized;
                    state.tiling = configure.tiling;
                    if state.programmatic_size_hint.is_some_and(|(_, [width, height])| {
                        configure.resizing
                            || configure.fullscreen
                            || configure.size == Some(size(px(width as f32), px(height as f32)))
                    }) {
                        clear_programmatic_size_hint(&mut state);
                    }
                    refresh_minimum_hint(&mut state).log_err();
                    // Limit interactive resizes to once per vblank
                    if configure.resizing && state.resize_throttle {
                        // Acknowledge the protocol serial even when this size
                        // is throttled; Begin/End has already been delivered.
                        configure.size = None;
                    } else if configure.resizing {
                        state.resize_throttle = true;
                    }
                    if !configure.fullscreen && !configure.maximized {
                        configure.size = if got_unmaximized
                            || (!state.presented && state.use_programmatic_size_hint)
                        {
                            // Hyprland proposes the monitor allocation before
                            // first-map floating rules run. A normal window's
                            // first buffer must use its requested client size;
                            // mapping a blank/full-monitor buffer to discover
                            // that rule both flashes and deadlocks retained UI.
                            Some(state.window_bounds.size)
                        } else {
                            compute_outer_size(state.inset(), configure.size, state.tiling)
                        };
                        if let Some(size) = configure.size {
                            state.window_bounds = Bounds {
                                origin: Point::default(),
                                size,
                            };
                        }
                    }
                    drop(state);
                    if let Some(size) = configure.size {
                        self.resize(size);
                    }
                    // A final non-resizing configure may carry dimensions not
                    // seen in the throttled active stream. Publish End only
                    // after those actual bounds have been applied. Keep its
                    // native Resizing=false observation; do not manufacture a
                    // live resize flag just to record the final dimensions.
                    if let Some(event @ WindowGeometryInteraction::Ended) = event {
                        if !self.state.borrow().placement.is_open() {
                            return;
                        }
                        self.deliver_geometry_interaction(event);
                    }
                }
            }
            let mut state = self.state.borrow_mut();
            if !state.placement.is_open() {
                return;
            }
            state.xdg_surface.ack_configure(serial);

            // These double-buffered properties belong to the next real buffer,
            // not the old buffer retained while its replacement is preparing.
            state.surface_geometry_dirty = true;

            // Minimum hints are double-buffered; acknowledge this configure
            // before committing the updated hint on the existing surface.
            if state.minimum_dirty {
                state.surface.commit();
                state.minimum_dirty = false;
            }

            let request_frame_callback = !state.acknowledged_first_configure;
            if request_frame_callback {
                state.acknowledged_first_configure = true;
                drop(state);
                self.frame();
            }
        }
    }

    pub fn handle_toplevel_decoration_event(&self, event: zxdg_toplevel_decoration_v1::Event) {
        if let zxdg_toplevel_decoration_v1::Event::Configure { mode } = event {
            match mode {
                WEnum::Value(zxdg_toplevel_decoration_v1::Mode::ServerSide) => {
                    {
                        let mut state = self.state.borrow_mut();
                        state.decorations = WindowDecorations::Server;
                        state.minimum_native_decoration = Some(WindowDecorations::Server);
                        refresh_minimum_hint(&mut state).log_err();
                        commit_minimum_hint(&mut state);
                    }
                    if let Some(mut appearance_changed) =
                        self.callbacks.borrow_mut().appearance_changed.as_mut()
                    {
                        appearance_changed();
                    }
                }
                WEnum::Value(zxdg_toplevel_decoration_v1::Mode::ClientSide) => {
                    {
                        let mut state = self.state.borrow_mut();
                        state.decorations = WindowDecorations::Client;
                        state.minimum_native_decoration = Some(WindowDecorations::Client);
                        refresh_minimum_hint(&mut state).log_err();
                        commit_minimum_hint(&mut state);
                    }
                    // Update background to be transparent
                    if let Some(mut appearance_changed) =
                        self.callbacks.borrow_mut().appearance_changed.as_mut()
                    {
                        appearance_changed();
                    }
                }
                WEnum::Value(_) => {
                    log::warn!("Unknown decoration mode");
                }
                WEnum::Unknown(v) => {
                    log::warn!("Unknown decoration mode: {}", v);
                }
            }
        }
    }

    pub fn handle_fractional_scale_event(&self, event: wp_fractional_scale_v1::Event) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            self.rescale(scale as f32 / 120.0);
        }
    }

    pub fn handle_toplevel_event(&self, event: xdg_toplevel::Event) -> bool {
        match event {
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                let size = if width == 0 || height == 0 {
                    None
                } else {
                    Some(size(px(width as f32), px(height as f32)))
                };

                let states = extract_states::<xdg_toplevel::State>(&states);

                let mut tiling = Tiling::default();
                let mut fullscreen = false;
                let mut maximized = false;
                let mut resizing = false;

                for state in states {
                    match state {
                        xdg_toplevel::State::Maximized => {
                            maximized = true;
                        }
                        xdg_toplevel::State::Fullscreen => {
                            fullscreen = true;
                        }
                        xdg_toplevel::State::Resizing => resizing = true,
                        xdg_toplevel::State::TiledTop => {
                            tiling.top = true;
                        }
                        xdg_toplevel::State::TiledLeft => {
                            tiling.left = true;
                        }
                        xdg_toplevel::State::TiledRight => {
                            tiling.right = true;
                        }
                        xdg_toplevel::State::TiledBottom => {
                            tiling.bottom = true;
                        }
                        _ => {
                            // noop
                        }
                    }
                }

                if fullscreen || maximized {
                    tiling = Tiling::tiled();
                }

                let mut state = self.state.borrow_mut();
                state.in_progress_configure = Some(InProgressConfigure {
                    size,
                    fullscreen,
                    maximized,
                    resizing,
                    tiling,
                });

                false
            }
            xdg_toplevel::Event::Close => {
                let mut cb = self.callbacks.borrow_mut();
                if let Some(mut should_close) = cb.should_close.take() {
                    let result = (should_close)();
                    cb.should_close = Some(should_close);
                    if result {
                        drop(cb);
                        self.close();
                    }
                    result
                } else {
                    true
                }
            }
            xdg_toplevel::Event::WmCapabilities { capabilities } => {
                let mut window_controls = WindowControls::default();

                let states = extract_states::<xdg_toplevel::WmCapabilities>(&capabilities);

                for state in states {
                    match state {
                        xdg_toplevel::WmCapabilities::Maximize => {
                            window_controls.maximize = true;
                        }
                        xdg_toplevel::WmCapabilities::Minimize => {
                            window_controls.minimize = true;
                        }
                        xdg_toplevel::WmCapabilities::Fullscreen => {
                            window_controls.fullscreen = true;
                        }
                        xdg_toplevel::WmCapabilities::WindowMenu => {
                            window_controls.window_menu = true;
                        }
                        _ => {}
                    }
                }

                let mut state = self.state.borrow_mut();
                state.in_progress_window_controls = Some(window_controls);
                false
            }
            _ => false,
        }
    }

    #[allow(clippy::mutable_key_type)]
    pub fn handle_surface_event(
        &self,
        event: wl_surface::Event,
        outputs: HashMap<ObjectId, Output>,
    ) {
        let mut state = self.state.borrow_mut();

        match event {
            wl_surface::Event::Enter { output } => {
                let id = output.id();

                let Some(output) = outputs.get(&id) else {
                    return;
                };

                state.outputs.insert(id, output.clone());

                let scale = state.primary_output_scale();

                // We use `PreferredBufferScale` instead to set the scale if it's available
                if state.surface.version() < wl_surface::EVT_PREFERRED_BUFFER_SCALE_SINCE {
                    state.buffer_scale = scale;
                    state.surface_geometry_dirty = true;
                    drop(state);
                    self.rescale(scale as f32);
                } else {
                    drop(state);
                    self.notify_output_changed();
                }
            }
            wl_surface::Event::Leave { output } => {
                state.outputs.remove(&output.id());

                let scale = state.primary_output_scale();

                // We use `PreferredBufferScale` instead to set the scale if it's available
                if state.surface.version() < wl_surface::EVT_PREFERRED_BUFFER_SCALE_SINCE {
                    state.buffer_scale = scale;
                    state.surface_geometry_dirty = true;
                    drop(state);
                    self.rescale(scale as f32);
                } else {
                    drop(state);
                    self.notify_output_changed();
                }
            }
            wl_surface::Event::PreferredBufferScale { factor } => {
                // We use `WpFractionalScale` instead to set the scale if it's available
                if state.globals.fractional_scale_manager.is_none() {
                    state.buffer_scale = factor;
                    state.surface_geometry_dirty = true;
                    drop(state);
                    self.rescale(factor as f32);
                }
            }
            _ => {}
        }
    }

    pub(super) fn update_output(&self, id: &ObjectId, output: &Output) {
        let mut state = self.state.borrow_mut();
        if let Some(current) = state.outputs.get_mut(id) {
            current.clone_from(output);
            drop(state);
            self.notify_output_changed();
        }
    }

    fn notify_output_changed(&self) {
        if let Some(callback) = self.callbacks.borrow_mut().moved.as_mut() {
            callback();
        }
    }

    pub fn handle_ime(&self, ime: ImeInput) {
        let mut state = self.state.borrow_mut();
        if let Some(mut input_handler) = state.input_handler.take() {
            drop(state);
            match ime {
                ImeInput::InsertText(text) => {
                    input_handler.replace_text_in_range(None, &text);
                }
                ImeInput::SetMarkedText(text) => {
                    input_handler.replace_and_mark_text_in_range(None, &text, None);
                }
                ImeInput::UnmarkText => {
                    input_handler.unmark_text();
                }
                ImeInput::DeleteText => {
                    if let Some(marked) = input_handler.marked_text_range() {
                        input_handler.replace_text_in_range(Some(marked), "");
                    }
                }
            }
            self.state.borrow_mut().input_handler = Some(input_handler);
        }
    }

    pub fn get_ime_area(&self) -> Option<Bounds<Pixels>> {
        let mut state = self.state.borrow_mut();
        let mut bounds: Option<Bounds<Pixels>> = None;
        if let Some(mut input_handler) = state.input_handler.take() {
            drop(state);
            if let Some(selection) = input_handler.marked_text_range() {
                bounds = input_handler.bounds_for_range(selection.start..selection.start);
            }
            self.state.borrow_mut().input_handler = Some(input_handler);
        }
        bounds
    }

    pub fn set_size_and_scale(&self, size: Option<Size<Pixels>>, scale: Option<f32>) {
        let (size, scale) = {
            let mut state = self.state.borrow_mut();
            if size.is_none_or(|size| size == state.bounds.size)
                && scale.is_none_or(|scale| scale == state.scale)
                && !state.render_error.is_pending()
            {
                return;
            }
            // A region belongs to the viewport for which it was requested.
            // Withdraw it before any resized/scaled buffer is committed; the
            // consumer must submit its newly fitted contour.
            state.backdrop_geometry = None;
            if let Some(size) = size {
                state.bounds.size = size;
            }
            if let Some(scale) = scale {
                state.scale = scale;
            }
            state.surface_geometry_dirty = true;
            (state.bounds.size, state.scale)
        };

        if let Some(ref mut fun) = self.callbacks.borrow_mut().resize {
            fun(size, scale);
        }
    }

    fn deliver_geometry_interaction(&self, event: WindowGeometryInteraction) {
        let callback = self.callbacks.borrow_mut().geometry_interaction.take();
        if let Some(mut callback) = callback {
            callback(event);
            if self.state.borrow().placement.is_open() {
                let mut callbacks = self.callbacks.borrow_mut();
                if callbacks.geometry_interaction.is_none() {
                    callbacks.geometry_interaction = Some(callback);
                }
            }
        }
    }

    pub fn resize(&self, size: Size<Pixels>) {
        self.set_size_and_scale(Some(size), None);
    }

    pub fn rescale(&self, scale: f32) {
        self.set_size_and_scale(None, Some(scale));
    }

    pub fn close(&self) {
        let mut callbacks = self.callbacks.borrow_mut();
        if let Some(fun) = callbacks.close.take() {
            fun()
        }
    }

    pub fn handle_input(&self, input: PlatformInput) {
        if let Some(ref mut fun) = self.callbacks.borrow_mut().input
            && !fun(input.clone()).propagate
        {
            return;
        }
        if let PlatformInput::KeyDown(event) = input
            && event.keystroke.modifiers.is_subset_of(&Modifiers::shift())
            && let Some(key_char) = &event.keystroke.key_char
        {
            let mut state = self.state.borrow_mut();
            if let Some(mut input_handler) = state.input_handler.take() {
                drop(state);
                input_handler.replace_text_in_range(None, key_char);
                self.state.borrow_mut().input_handler = Some(input_handler);
            }
        }
    }

    pub fn set_retained_frame_hold(&self, held: bool) {
        let mut state = self.state.borrow_mut();
        if state.retained_hold == held {
            return;
        }
        state.retained_hold = held;
        if held {
            return;
        }
        let paused = state.frames_paused;
        let executor = state.globals.executor.clone();
        drop(state);
        if paused {
            let weak = Rc::downgrade(&self.state);
            let callbacks = Rc::downgrade(&self.callbacks);
            Self::resume_frames(&weak, &callbacks, &executor);
        }
    }

    pub fn set_focused(&self, focus: bool) {
        self.state.borrow_mut().active = focus;
        if let Some(ref mut fun) = self.callbacks.borrow_mut().active_status_change {
            fun(focus);
        }
    }

    pub fn set_hovered(&self, focus: bool) {
        if let Some(ref mut fun) = self.callbacks.borrow_mut().hover_status_change {
            fun(focus);
        }
    }

    pub fn set_appearance(&mut self, appearance: WindowAppearance) {
        self.state.borrow_mut().appearance = appearance;

        let mut callbacks = self.callbacks.borrow_mut();
        if let Some(ref mut fun) = callbacks.appearance_changed {
            (fun)()
        }
    }

    pub fn primary_output_scale(&self) -> i32 {
        self.state.borrow_mut().primary_output_scale()
    }
}

fn extract_states<'a, S: TryFrom<u32> + 'a>(states: &'a [u8]) -> impl Iterator<Item = S> + 'a
where
    <S as TryFrom<u32>>::Error: 'a,
{
    states
        .chunks_exact(4)
        .flat_map(TryInto::<[u8; 4]>::try_into)
        .map(u32::from_ne_bytes)
        .flat_map(S::try_from)
}

impl rwh::HasWindowHandle for WaylandWindow {
    fn window_handle(&self) -> Result<rwh::WindowHandle<'_>, rwh::HandleError> {
        let surface = self.0.surface().id().as_ptr() as *mut libc::c_void;
        let c_ptr = NonNull::new(surface).ok_or(rwh::HandleError::Unavailable)?;
        let handle = rwh::WaylandWindowHandle::new(c_ptr);
        let raw_handle = rwh::RawWindowHandle::Wayland(handle);
        Ok(unsafe { rwh::WindowHandle::borrow_raw(raw_handle) })
    }
}

impl rwh::HasDisplayHandle for WaylandWindow {
    fn display_handle(&self) -> Result<rwh::DisplayHandle<'_>, rwh::HandleError> {
        let display = self
            .0
            .surface()
            .backend()
            .upgrade()
            .ok_or(rwh::HandleError::Unavailable)?
            .display_ptr() as *mut libc::c_void;

        let c_ptr = NonNull::new(display).ok_or(rwh::HandleError::Unavailable)?;
        let handle = rwh::WaylandDisplayHandle::new(c_ptr);
        let raw_handle = rwh::RawDisplayHandle::Wayland(handle);
        Ok(unsafe { rwh::DisplayHandle::borrow_raw(raw_handle) })
    }
}

impl PlatformWindow for WaylandWindow {
    fn bounds(&self) -> Bounds<Pixels> {
        self.borrow().bounds
    }

    fn is_maximized(&self) -> bool {
        self.borrow().maximized
    }

    fn window_bounds(&self) -> WindowBounds {
        let state = self.borrow();
        if state.fullscreen {
            WindowBounds::Fullscreen(state.window_bounds)
        } else if state.maximized {
            WindowBounds::Maximized(state.window_bounds)
        } else {
            drop(state);
            WindowBounds::Windowed(self.bounds())
        }
    }

    fn inner_window_bounds(&self) -> WindowBounds {
        let state = self.borrow();
        if state.fullscreen {
            WindowBounds::Fullscreen(state.window_bounds)
        } else if state.maximized {
            WindowBounds::Maximized(state.window_bounds)
        } else {
            let inset = state.inset();
            drop(state);
            WindowBounds::Windowed(self.bounds().inset(inset))
        }
    }

    fn content_size(&self) -> Size<Pixels> {
        self.borrow().bounds.size
    }

    fn resize(&mut self, size: Size<Pixels>) {
        let mut state = self.borrow_mut();
        if state.native_resizing == Some(true) {
            log::warn!("programmatic size refused during native Wayland resize");
            return;
        }
        let Some(generation) = state.placement.queue().log_err() else {
            return;
        };
        // XDG geometry uses logical surface-local coordinates, not framebuffer
        // pixels or the requested global origin. Match configure/ack geometry.
        let geometry = inset_by_tiling(
            Bounds::new(Point::default(), size),
            state.inset(),
            state.tiling,
        );
        let Some([x, y, width, height]) =
            crate::platform::window_placement::device_rect(geometry, 1.0).log_err()
        else {
            return;
        };
        let expected_inset = state.inset();
        let expected_tiling = state.tiling;
        let owner = Rc::downgrade(&self.0.state);
        let callbacks = Rc::downgrade(&self.0.callbacks);
        state
            .globals
            .executor
            .spawn(async move {
                let (Some(state), Some(callbacks)) = (owner.upgrade(), callbacks.upgrade()) else {
                    return;
                };
                let use_hint = {
                    let mut state = state.borrow_mut();
                    if !state.placement.is_current(generation)
                        || state.native_resizing == Some(true)
                        || state.inset() != expected_inset
                        || state.tiling != expected_tiling
                    {
                        return;
                    }
                    if state.use_programmatic_size_hint && !state.fullscreen {
                        // Hyprland reconciles floating geometry on commit.
                        // Only configure can establish the resulting viewport.
                        if state.programmatic_size_hint.is_some_and(|(_, requested)| requested == [width, height]) {
                            return;
                        }
                        state.toplevel.set_min_size(width, height);
                        state.toplevel.set_max_size(width, height);
                        state.programmatic_size_hint = Some((generation, [width, height]));
                        state.minimum_dirty = true;
                        commit_minimum_hint(&mut state);
                        true
                    } else {
                        state.xdg_surface.set_window_geometry(x, y, width, height);
                        false
                    }
                };
                if !use_hint {
                    WaylandWindowStatePtr { state, callbacks }.resize(size);
                    return;
                }
                drop(state);
                drop(callbacks);
                smol::Timer::after(Duration::from_millis(700)).await;
                if let Some(state) = owner.upgrade() {
                    let mut state = state.borrow_mut();
                    if state.placement.is_open()
                        && state.programmatic_size_hint.is_some_and(|(owner, _)| owner == generation)
                    {
                        clear_programmatic_size_hint(&mut state);
                        refresh_minimum_hint(&mut state).log_err();
                        commit_minimum_hint(&mut state);
                    }
                }
            })
            .detach();
    }

    fn request_bounds(&mut self, _bounds: Bounds<Pixels>) -> anyhow::Result<()> {
        anyhow::bail!("Wayland xdg-shell does not provide global window positioning")
    }

    fn is_in_live_resize(&self) -> anyhow::Result<Option<bool>> {
        let state = self.borrow();
        anyhow::ensure!(
            state.placement.is_open(),
            "native Wayland window owner is closed"
        );
        Ok(state.native_resizing)
    }

    fn set_resizable(&mut self, _enabled: bool) -> anyhow::Result<()> {
        anyhow::bail!(
            "Wayland xdg-shell has no mandatory resizable-style toggle; min/max size hints are advisory"
        )
    }

    fn resizability(&self) -> anyhow::Result<Option<bool>> {
        Ok(None)
    }

    fn set_minimum_frame_size(
        &mut self,
        size: Size<Pixels>,
    ) -> anyhow::Result<crate::MinimumSizeSupport> {
        crate::platform::window_minimum::validate(size)?;
        let mut state = self.borrow_mut();
        anyhow::ensure!(
            state.placement.is_open(),
            "native Wayland window owner is closed"
        );
        anyhow::ensure!(
            state.acknowledged_first_configure,
            "Wayland frame geometry is not configured yet"
        );
        anyhow::ensure!(
            !state.fullscreen && !state.maximized && state.native_resizing != Some(true),
            "native Wayland configure owns minimum policy"
        );
        anyhow::ensure!(
            state.decorations == WindowDecorations::Client
                && state.minimum_native_decoration == Some(WindowDecorations::Client),
            "Wayland server or unconfirmed decoration extents cannot establish an outer-frame minimum"
        );
        crate::platform::window_minimum::wayland_geometry(size, state.inset(), state.tiling)?;
        state.minimum_frame_request = Some(size);
        refresh_minimum_hint(&mut state)?;
        commit_minimum_hint(&mut state);
        Ok(crate::MinimumSizeSupport::WindowManagerHint)
    }

    fn minimum_frame_size(&self) -> anyhow::Result<Option<crate::MinimumFrameSizeObservation>> {
        let state = self.borrow();
        anyhow::ensure!(
            state.placement.is_open(),
            "native Wayland window owner is closed"
        );
        if let Some(error) = &state.minimum_error {
            anyhow::bail!("Wayland minimum hint is unavailable: {error}");
        }
        // xdg-shell has no minimum getter or enforcement acknowledgment. Our
        // sent request/cache cannot establish a compositor observation.
        Ok(None)
    }

    fn scale_factor(&self) -> f32 {
        self.borrow().scale
    }

    fn appearance(&self) -> WindowAppearance {
        self.borrow().appearance
    }

    fn display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        let state = self.borrow();
        state.display.as_ref().map(|(id, display)| {
            Rc::new(WaylandDisplay {
                id: id.clone(),
                name: display.name.clone(),
                bounds: display.bounds.to_pixels(state.scale),
            }) as Rc<dyn PlatformDisplay>
        })
    }

    fn mouse_position(&self) -> Point<Pixels> {
        self.borrow()
            .client
            .get_client()
            .borrow()
            .mouse_location
            .unwrap_or_default()
    }

    fn modifiers(&self) -> Modifiers {
        self.borrow().client.get_client().borrow().modifiers
    }

    fn capslock(&self) -> Capslock {
        self.borrow().client.get_client().borrow().capslock
    }

    fn set_input_handler(&mut self, input_handler: PlatformInputHandler) {
        self.borrow_mut().input_handler = Some(input_handler);
    }

    fn take_input_handler(&mut self) -> Option<PlatformInputHandler> {
        self.borrow_mut().input_handler.take()
    }

    fn prompt(
        &self,
        _level: PromptLevel,
        _msg: &str,
        _detail: Option<&str>,
        _answers: &[PromptButton],
    ) -> Option<Receiver<usize>> {
        None
    }

    fn activate(&self) {
        // Try to request an activation token. Even though the activation is likely going to be rejected,
        // KWin and Mutter can use the app_id to visually indicate we're requesting attention.
        let state = self.borrow();
        if let (Some(activation), Some(app_id)) = (&state.globals.activation, state.app_id.clone())
        {
            state.client.set_pending_activation(state.surface.id());
            let token = activation.get_activation_token(&state.globals.qh, ());
            // The serial isn't exactly important here, since the activation is probably going to be rejected anyway.
            let serial = state.client.get_serial(SerialKind::MousePress);
            token.set_app_id(app_id);
            token.set_serial(serial, &state.globals.seat);
            token.set_surface(&state.surface);
            token.commit();
        }
    }

    fn is_active(&self) -> bool {
        self.borrow().active
    }

    fn is_hovered(&self) -> bool {
        self.borrow().hovered
    }

    fn set_title(&mut self, title: &str) {
        self.borrow().toplevel.set_title(title.to_string());
    }

    fn set_app_id(&mut self, app_id: &str) {
        let mut state = self.borrow_mut();
        state.toplevel.set_app_id(app_id.to_owned());
        state.app_id = Some(app_id.to_owned());
    }

    fn set_background_appearance(&self, background_appearance: WindowBackgroundAppearance) {
        let mut state = self.borrow_mut();
        state.background_appearance = background_appearance;
        update_window(state);
    }

    fn set_input_bounds(&self, bounds: Option<Bounds<Pixels>>) {
        let mut state = self.borrow_mut();
        if state.input_bounds == bounds {
            return;
        }
        state.input_bounds = bounds;
        state.input_bounds_dirty = true;
    }

    fn set_backdrop_region(
        &self,
        region: Option<Bounds<Pixels>>,
        corner_radius: Pixels,
    ) -> anyhow::Result<BackdropSupport> {
        let mut state = self.borrow_mut();
        crate::platform::validate_backdrop_region(region, corner_radius, state.bounds.size)?;
        let removing = region.is_none() && state.backdrop.is_some();
        state.backdrop_geometry = region.map(|bounds| BackdropGeometry::Rounded(BackdropRegion {
            bounds,
            radius: corner_radius,
        }));
        let support = state.sync_backdrop();
        // Removal can safely take effect while idle, without waiting for a new
        // buffer. New contours remain synchronized with the next frame commit.
        if removing && state.presented && state.acknowledged_first_configure
            && !state.surface_geometry_dirty && !state.render_error.is_pending()
        {
            state.surface.commit();
        }
        Ok(support)
    }

    fn set_backdrop_contour(
        &self,
        contour: Option<Arc<crate::PaintContour>>,
    ) -> anyhow::Result<BackdropSupport> {
        let mut state = self.borrow_mut();
        crate::platform::validate_backdrop_contour(contour.as_deref(), state.bounds.size)?;
        let removing = contour.is_none() && state.backdrop.is_some();
        state.backdrop_geometry = contour.map(BackdropGeometry::Contour);
        let support = state.sync_backdrop();
        if removing && state.presented && state.acknowledged_first_configure
            && !state.surface_geometry_dirty && !state.render_error.is_pending()
        {
            state.surface.commit();
        }
        Ok(support)
    }

    fn minimize(&self) {
        self.borrow().toplevel.set_minimized();
    }

    fn zoom(&self) {
        let state = self.borrow();
        if !state.maximized {
            state.toplevel.set_maximized();
        } else {
            state.toplevel.unset_maximized();
        }
    }

    fn toggle_fullscreen(&self) {
        let mut state = self.borrow_mut();
        if !state.fullscreen {
            state.toplevel.set_fullscreen(None);
        } else {
            state.toplevel.unset_fullscreen();
        }
    }

    fn is_fullscreen(&self) -> bool {
        self.borrow().fullscreen
    }

    fn on_request_frame(&self, callback: Box<dyn FnMut(RequestFrameOptions)>) {
        self.0.callbacks.borrow_mut().request_frame = Some(callback);
        // The first configure can arrive while the GPUI window is still
        // wiring this callback. That path commits the surface with no buffer,
        // and Hyprland then never delivers the frame callback.
        let missed = {
            let state = self.borrow();
            state.acknowledged_first_configure && !state.presented
        };
        if missed {
            self.0.frame();
        }
    }

    fn on_input(&self, callback: Box<dyn FnMut(PlatformInput) -> crate::DispatchEventResult>) {
        self.0.callbacks.borrow_mut().input = Some(callback);
    }

    fn on_active_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.0.callbacks.borrow_mut().active_status_change = Some(callback);
    }

    fn on_hover_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.0.callbacks.borrow_mut().hover_status_change = Some(callback);
    }

    fn on_resize(&self, callback: Box<dyn FnMut(Size<Pixels>, f32)>) {
        self.0.callbacks.borrow_mut().resize = Some(callback);
    }

    fn on_geometry_interaction(
        &self,
        callback: Box<dyn FnMut(WindowGeometryInteraction)>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.borrow().placement.is_open(),
            "native Wayland window owner is closed"
        );
        self.0.callbacks.borrow_mut().geometry_interaction = Some(callback);
        Ok(())
    }

    fn on_moved(&self, callback: Box<dyn FnMut()>) {
        self.0.callbacks.borrow_mut().moved = Some(callback);
    }

    fn on_should_close(&self, callback: Box<dyn FnMut() -> bool>) {
        self.0.callbacks.borrow_mut().should_close = Some(callback);
    }

    fn on_close(&self, callback: Box<dyn FnOnce()>) {
        self.0.callbacks.borrow_mut().close = Some(callback);
    }

    fn on_hit_test_window_control(&self, _callback: Box<dyn FnMut() -> Option<WindowControlArea>>) {
    }

    fn on_appearance_changed(&self, callback: Box<dyn FnMut()>) {
        self.0.callbacks.borrow_mut().appearance_changed = Some(callback);
    }

    fn draw(&self, scene: &Scene) {
        let mut state = self.borrow_mut();
        if state.input_bounds_dirty {
            if let Some(bounds) = state.input_bounds {
                let region = state.globals.compositor.create_region(&state.globals.qh, ());
                region.add(
                    bounds.origin.x.0.round() as i32,
                    bounds.origin.y.0.round() as i32,
                    (bounds.size.width.0.round() as i32).max(1),
                    (bounds.size.height.0.round() as i32).max(1),
                );
                state.surface.set_input_region(Some(&region));
                region.destroy();
            } else {
                state.surface.set_input_region(None);
            }
            state.input_bounds_dirty = false;
        }
        let executor = state.globals.executor.clone();
        if state.surface_geometry_dirty {
            // Do not reconfigure/destroy the displayed swapchain from a
            // configure callback while its replacement scene is still pending.
            let device_size = state.bounds.to_device_pixels(state.scale).size;
            let result = state.renderer.update_drawable_size(device_size);
            if !state.render_error.handle(result, &executor) {
                // Keep the compositor's last buffer and wait for a new configure,
                // rather than retrying the failed allocation on every frame.
                state.surface_geometry_dirty = false;
                return;
            }
            if let Some(viewport) = &state.viewport {
                viewport.set_destination(
                    state.bounds.size.width.0 as i32,
                    state.bounds.size.height.0 as i32,
                );
            }
            // A scaled backing buffer need not divide evenly by the output
            // scale. The viewporter supplies the exact logical destination.
            let scale = if state.renderer.is_scaled() { 1 } else { state.buffer_scale };
            state.surface.set_buffer_scale(scale);
            let geometry = inset_by_tiling(
                state.bounds.map_origin(|_| px(0.0)),
                state.inset(),
                state.tiling,
            )
            .map(|v| v.0 as i32)
            .map_size(|v| if v <= 0 { 1 } else { v });
            state.xdg_surface.set_window_geometry(
                geometry.origin.x, geometry.origin.y,
                geometry.size.width, geometry.size.height,
            );
            state.surface_geometry_dirty = false;
        }
        let result = state.renderer.draw(scene);
        if state.render_error.handle(result, &executor) {
            state.render_error.clear();
            state.presented = true;
            state.drew_this_frame = true;
        }
    }

    fn retire_presented_scene(&self) -> anyhow::Result<()> {
        let backend = self.borrow().surface.backend().upgrade()
            .ok_or_else(|| anyhow::anyhow!("Wayland connection unavailable for frame retirement"))?;
        backend.flush()?;
        self.borrow_mut().drew_this_frame = false;
        self.draw(&Scene::default());
        anyhow::ensure!(self.borrow().drew_this_frame, "The neutral viewport buffer was not submitted");
        self.completed_frame();
        // An external compositor IPC resize must not overtake this commit.
        wayland_client::Connection::from_backend(backend).roundtrip()?;
        Ok(())
    }

    fn can_present_now(&self) -> bool {
        let state = self.borrow();
        state.presented && state.active && !state.retained_hold
            && !state.surface_geometry_dirty && !state.render_error.is_pending()
    }

    fn completed_frame(&self) {
        let state = self.borrow();
        if !state.render_error.is_pending() {
            state.surface.commit();
        }
    }

    fn set_retained_frame_hold(&self, held: bool) {
        self.0.set_retained_frame_hold(held);
    }

    fn frame_waker(&self) -> Option<Rc<dyn Fn()>> {
        let state = Rc::downgrade(&self.0.state);
        let callbacks = Rc::downgrade(&self.0.callbacks);
        let executor = self.borrow().globals.executor.clone();
        Some(Rc::new(move || WaylandWindowStatePtr::resume_frames(&state, &callbacks, &executor)))
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        let state = self.borrow();
        state.renderer.sprite_atlas().clone()
    }

    fn show_window_menu(&self, position: Point<Pixels>) {
        let state = self.borrow();
        let serial = state.client.get_serial(SerialKind::MousePress);
        state.toplevel.show_window_menu(
            &state.globals.seat,
            serial,
            position.x.0 as i32,
            position.y.0 as i32,
        );
    }

    fn start_window_move(&self) {
        let state = self.borrow();
        let serial = state.client.get_serial(SerialKind::MousePress);
        state.toplevel._move(&state.globals.seat, serial);
    }

    fn start_window_resize(&self, edge: crate::ResizeEdge) {
        let state = self.borrow();
        state.toplevel.resize(
            &state.globals.seat,
            state.client.get_serial(SerialKind::MousePress),
            edge.to_xdg(),
        )
    }

    fn window_decorations(&self) -> Decorations {
        let state = self.borrow();
        match state.decorations {
            WindowDecorations::Server => Decorations::Server,
            WindowDecorations::Client => Decorations::Client {
                tiling: state.tiling,
            },
        }
    }

    fn request_decorations(&self, decorations: WindowDecorations) {
        let mut state = self.borrow_mut();
        state.decorations = decorations;
        if let Some(decoration) = state.decoration.as_ref() {
            decoration.set_mode(decorations.to_xdg());
            update_window(state);
        }
    }

    fn window_controls(&self) -> WindowControls {
        self.borrow().window_controls
    }

    fn set_client_inset(&self, inset: Pixels) {
        let mut state = self.borrow_mut();
        if Some(inset) != state.client_inset {
            state.client_inset = Some(inset);
            update_window(state);
        }
    }

    fn update_ime_position(&self, bounds: Bounds<Pixels>) {
        let state = self.borrow();
        state.client.update_ime_position(bounds);
    }

    fn gpu_specs(&self) -> Option<GpuSpecs> {
        self.borrow().renderer.gpu_specs().into()
    }
}

fn clear_programmatic_size_hint(state: &mut WaylandWindowState) {
    if state.programmatic_size_hint.take().is_some() {
        let [width, height] = state.minimum_last_sent.unwrap_or([0, 0]);
        state.toplevel.set_min_size(width, height);
        state.toplevel.set_max_size(0, 0);
        state.minimum_dirty = true;
    }
}

fn refresh_minimum_hint(state: &mut WaylandWindowState) -> anyhow::Result<()> {
    if !state.placement.is_open() {
        anyhow::bail!("native Wayland minimum owner is closed");
    }
    if state.programmatic_size_hint.is_some() {
        return Ok(());
    }
    let Some(frame) = state.minimum_frame_request else {
        return Ok(());
    };
    let result = (|| {
        anyhow::ensure!(
            state.decorations == WindowDecorations::Client
                && state.minimum_native_decoration == Some(WindowDecorations::Client),
            "server or unconfirmed decoration extents are unsupported"
        );
        crate::platform::window_minimum::wayland_geometry(frame, state.inset(), state.tiling)
    })();
    match result {
        Ok([width, height]) => {
            // No maximum is set by this backend; retain that existing protocol
            // policy. Window geometry is logical, independent of buffer scale.
            if state.minimum_last_sent != Some([width, height]) {
                state.toplevel.set_min_size(width, height);
                state.minimum_last_sent = Some([width, height]);
                state.minimum_dirty = true;
            }
            state.minimum_error = None;
            Ok(())
        }
        Err(error) => {
            // Withdraw the obsolete hint, preserving compositor authority.
            // This is explicitly unsupported, never a fallback rectangle.
            if state.minimum_last_sent.take().is_some() {
                state.toplevel.set_min_size(0, 0);
                state.minimum_dirty = true;
            }
            state.minimum_error = Some(error.to_string());
            Err(error)
        }
    }
}

fn commit_minimum_hint(state: &mut WaylandWindowState) {
    if state.minimum_dirty
        && state.acknowledged_first_configure
        && state.placement.is_open()
        && !state.render_error.is_pending()
    {
        state.surface.commit();
        state.minimum_dirty = false;
    }
}

fn update_window(mut state: RefMut<WaylandWindowState>) {
    refresh_minimum_hint(&mut state).log_err();
    commit_minimum_hint(&mut state);
    let opaque = !state.is_transparent();

    let executor = state.globals.executor.clone();
    let result = state.renderer.update_transparency(!opaque);
    if !state.render_error.handle(result, &executor) {
        return;
    }
    let mut opaque_area = state.window_bounds.map(|v| v.0 as i32);
    opaque_area.inset(state.inset().0 as i32);

    let region = state
        .globals
        .compositor
        .create_region(&state.globals.qh, ());
    region.add(
        opaque_area.origin.x,
        opaque_area.origin.y,
        opaque_area.size.width,
        opaque_area.size.height,
    );

    // Note that rounded corners make this rectangle API hard to work with.
    // As this is common when using CSD, let's just disable this API.
    if state.background_appearance == WindowBackgroundAppearance::Opaque
        && state.decorations == WindowDecorations::Server
    {
        // Promise the compositor that this region of the window surface
        // contains no transparent pixels. This allows the compositor to skip
        // updating whatever is behind the surface for better performance.
        state.surface.set_opaque_region(Some(&region));
    } else {
        state.surface.set_opaque_region(None);
    }

    region.destroy();
}

impl WindowDecorations {
    fn to_xdg(self) -> zxdg_toplevel_decoration_v1::Mode {
        match self {
            WindowDecorations::Client => zxdg_toplevel_decoration_v1::Mode::ClientSide,
            WindowDecorations::Server => zxdg_toplevel_decoration_v1::Mode::ServerSide,
        }
    }
}

impl ResizeEdge {
    fn to_xdg(self) -> xdg_toplevel::ResizeEdge {
        match self {
            ResizeEdge::Top => xdg_toplevel::ResizeEdge::Top,
            ResizeEdge::TopRight => xdg_toplevel::ResizeEdge::TopRight,
            ResizeEdge::Right => xdg_toplevel::ResizeEdge::Right,
            ResizeEdge::BottomRight => xdg_toplevel::ResizeEdge::BottomRight,
            ResizeEdge::Bottom => xdg_toplevel::ResizeEdge::Bottom,
            ResizeEdge::BottomLeft => xdg_toplevel::ResizeEdge::BottomLeft,
            ResizeEdge::Left => xdg_toplevel::ResizeEdge::Left,
            ResizeEdge::TopLeft => xdg_toplevel::ResizeEdge::TopLeft,
        }
    }
}

/// The configuration event is in terms of the window geometry, which we are constantly
/// updating to account for the client decorations. But that's not the area we want to render
/// to, due to our intrusize CSD. So, here we calculate the 'actual' size, by adding back in the insets
fn compute_outer_size(
    inset: Pixels,
    new_size: Option<Size<Pixels>>,
    tiling: Tiling,
) -> Option<Size<Pixels>> {
    new_size.map(|mut new_size| {
        if !tiling.top {
            new_size.height += inset;
        }
        if !tiling.bottom {
            new_size.height += inset;
        }
        if !tiling.left {
            new_size.width += inset;
        }
        if !tiling.right {
            new_size.width += inset;
        }

        new_size
    })
}

fn inset_by_tiling(mut bounds: Bounds<Pixels>, inset: Pixels, tiling: Tiling) -> Bounds<Pixels> {
    if !tiling.top {
        bounds.origin.y += inset;
        bounds.size.height -= inset;
    }
    if !tiling.bottom {
        bounds.size.height -= inset;
    }
    if !tiling.left {
        bounds.origin.x += inset;
        bounds.size.width -= inset;
    }
    if !tiling.right {
        bounds.size.width -= inset;
    }

    bounds
}

#[cfg(test)]
mod backdrop_tests {
    use super::*;
    use crate::point;

    fn polygon(points: &[[f32; 2]]) -> crate::PaintContour {
        crate::PaintContour::from_polygon(points.iter()
            .map(|[x, y]| point(px(*x), px(*y))).collect()).unwrap()
    }

    #[test]
    fn immutable_contour_cache_reuses_shared_and_equal_geometry() {
        let contour = Arc::new(polygon(&[[2.0, 2.0], [42.0, 2.0], [42.0, 32.0], [2.0, 32.0]]));
        let original = BackdropGeometry::Contour(contour.clone());
        let applied = (original.clone(), BackdropProtocol::Ext);
        for request in [
            BackdropGeometry::Contour(contour.clone()),
            BackdropGeometry::Contour(Arc::new((*contour).clone())),
        ] {
            assert_eq!(backdrop_update(Some(&request), Some(&applied), Some(BackdropProtocol::Ext)),
                BackdropUpdate::Unchanged);
        }
        let changed = BackdropGeometry::Contour(Arc::new((*contour).clone()
            .with_analytic(crate::AnalyticOutline {
                reference: contour.bounds(), radius: px(10.0), level: px(0.0),
                continuous: true, compress: true,
            }).unwrap()));
        assert_eq!(backdrop_update(Some(&changed), Some(&applied), Some(BackdropProtocol::Ext)),
            BackdropUpdate::Apply(changed, BackdropProtocol::Ext));
    }

    #[test]
    fn actual_crown_compression_and_analytic_holes_clip_native_blur() {
        for (width, height, radius) in [(120.0, 80.0, 26.0), (60.0, 40.0, 20.0)] {
            let bounds = Bounds::new(point(px(2.0), px(2.0)), size(px(width), px(height)));
            let outer = polygon(&[
                [2.0, 2.0], [2.0 + width, 2.0],
                [2.0 + width, 2.0 + height], [2.0, 2.0 + height],
            ]).with_analytic(crate::AnalyticOutline {
                reference: bounds, radius: px(radius), level: px(0.0),
                continuous: true, compress: true,
            }).unwrap();
            let hole = polygon(&[[22.0, 16.0], [38.0, 16.0], [38.0, 26.0], [22.0, 26.0]])
                .with_analytic(crate::AnalyticOutline {
                    reference: Bounds::new(point(px(22.0), px(16.0)), size(px(16.0), px(10.0))),
                    radius: px(4.0), level: px(0.0), continuous: false, compress: false,
                }).unwrap();
            let compound = crate::PaintContour::with_holes(&outer, vec![hole.clone()]).unwrap();
            let mut rectangles = Vec::new();
            assert!(contour_backdrop_rectangles(&compound, &mut |r| rectangles.push(r)));
            let outer = outer.analytic().unwrap().scaled(1.0);
            let hole = hole.analytic().unwrap().scaled(1.0);
            for [x, y, width, height] in rectangles {
                for row in y..y + height {
                    for column in x..x + width {
                        for dy in [0.0, 0.5, 1.0] {
                            for dx in [0.0, 0.5, 1.0] {
                                let p = [column as f32 + dx, row as f32 + dy];
                                assert!(outer.sdf(p) <= 0.0, "blur escaped actual Crown at {p:?}");
                                assert!(hole.sdf(p) >= 0.0, "blur entered analytic hole at {p:?}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn original_cubic_and_concave_hole_boundaries_exclude_whole_cells() {
        use crate::ContourSegment::{CubicTo, LineTo};
        let outer = crate::PaintContour::from_closed_segments(point(px(2.0), px(12.0)), vec![
            CubicTo(point(px(2.0), px(2.0)), point(px(10.0), px(2.0)), point(px(12.0), px(2.0))),
            LineTo(point(px(46.0), px(2.0))),
            CubicTo(point(px(58.0), px(2.0)), point(px(58.0), px(18.0)), point(px(58.0), px(20.0))),
            LineTo(point(px(58.0), px(40.0))),
            LineTo(point(px(2.0), px(40.0))),
        ]).unwrap();
        let hole = polygon(&[
            [18.0, 12.0], [40.0, 12.0], [40.0, 32.0],
            [30.0, 32.0], [30.0, 24.0], [18.0, 24.0],
        ]);
        let compound = crate::PaintContour::with_holes(&outer, vec![hole]).unwrap();
        let hit = compound.hit_region(1.0, compound.bounds()).unwrap();
        let mut rectangles = Vec::new();
        assert!(contour_backdrop_rectangles(&compound, &mut |r| rectangles.push(r)));
        for [x, y, width, height] in rectangles {
            for row in y..y + height {
                for column in x..x + width {
                    for dy in [0.0, 0.5, 1.0] {
                        for dx in [0.0, 0.5, 1.0] {
                            let p = point(px(column as f32 + dx), px(row as f32 + dy));
                            assert!(hit.contains(p), "blur escaped original cubic/hole mask at {p:?}");
                        }
                    }
                }
            }
        }
    }

    fn region(x: f32, y: f32, width: f32, height: f32, radius: f32) -> BackdropRegion {
        BackdropRegion {
            bounds: Bounds::new(point(px(x), px(y)), size(px(width), px(height))),
            radius: px(radius),
        }
    }

    #[test]
    fn geometry_must_be_finite_nonnegative_and_fitted() {
        let viewport = size(px(100.0), px(80.0));
        let valid = region(10.5, 8.25, 80.0, 60.0, 30.0);
        let validate = |value: BackdropRegion| {
            crate::platform::validate_backdrop_region(Some(value.bounds), value.radius, viewport)
        };
        assert!(validate(valid).is_ok());
        for invalid in [
            region(-0.1, 0.0, 80.0, 60.0, 0.0),
            region(0.0, f32::NAN, 80.0, 60.0, 0.0),
            region(0.0, 0.0, f32::INFINITY, 60.0, 0.0),
            region(0.0, 0.0, -1.0, 60.0, 0.0),
            region(20.1, 0.0, 80.0, 60.0, 0.0),
            region(0.0, 20.1, 80.0, 60.0, 0.0),
            region(0.0, 0.0, 80.0, 60.0, 30.1),
            region(0.0, 0.0, 80.0, 60.0, -1.0),
            region(0.0, 0.0, 80.0, 60.0, f32::NAN),
        ] {
            assert!(validate(invalid).is_err(), "{invalid:?}");
        }
        assert!(crate::platform::validate_backdrop_region(None, px(0.0), viewport).is_ok());
        assert!(crate::platform::validate_backdrop_region(None, px(f32::INFINITY), viewport).is_err());
    }

    #[test]
    fn official_capability_loss_cannot_be_bypassed_by_kde() {
        assert_eq!(backdrop_protocol(false, false, false), None);
        assert_eq!(backdrop_protocol(false, false, true), Some(BackdropProtocol::Kde));
        assert_eq!(backdrop_protocol(true, true, true), Some(BackdropProtocol::Ext));
        assert_eq!(backdrop_protocol(true, false, true), None);
        assert_eq!(backdrop_protocol(true, false, false), None);
        assert_eq!(backdrop_protocol(true, true, false), Some(BackdropProtocol::Ext));
    }

    #[test]
    fn cached_requests_only_change_for_new_geometry_or_native_support() {
        let original = BackdropGeometry::Rounded(region(10.0, 10.0, 60.0, 40.0, 10.0));
        let applied = (original.clone(), BackdropProtocol::Ext);
        assert_eq!(backdrop_update(Some(&original), Some(&applied), Some(BackdropProtocol::Ext)),
            BackdropUpdate::Unchanged);
        assert_eq!(backdrop_update(Some(&original), Some(&applied), None),
            BackdropUpdate::Remove(BackdropSupport::Unsupported));
        assert_eq!(backdrop_update(None, Some(&applied), Some(BackdropProtocol::Ext)),
            BackdropUpdate::Remove(BackdropSupport::Accepted));
        assert_eq!(backdrop_update(None, Some(&applied), None),
            BackdropUpdate::Remove(BackdropSupport::Unsupported));
        for changed in [
            region(11.0, 10.0, 60.0, 40.0, 10.0),
            region(10.0, 10.0, 61.0, 40.0, 10.0),
            region(10.0, 10.0, 60.0, 40.0, 11.0),
        ] {
            let changed = BackdropGeometry::Rounded(changed);
            assert_eq!(backdrop_update(Some(&changed), Some(&applied), Some(BackdropProtocol::Ext)),
                BackdropUpdate::Apply(changed, BackdropProtocol::Ext));
        }
        assert_eq!(backdrop_update(Some(&original), Some(&applied), Some(BackdropProtocol::Kde)),
            BackdropUpdate::Apply(original.clone(), BackdropProtocol::Kde));
        // Invalidating after resize/scale or capability withdrawal forces a
        // fresh native request even when a later fitted contour is equal.
        assert_eq!(backdrop_update(Some(&original), None, Some(BackdropProtocol::Ext)),
            BackdropUpdate::Apply(original, BackdropProtocol::Ext));
    }

    #[test]
    fn empty_and_subpixel_contours_never_request_whole_surface_blur() {
        for value in [
            region(0.0, 0.0, 0.0, 10.0, 0.0),
            region(0.0, 0.0, 10.0, 0.0, 0.0),
            region(0.25, 0.25, 0.5, 0.5, 0.25),
            region(0.0, 0.0, 1.0, 1.0, 0.5),
        ] {
            assert!(!backdrop_rectangles(value, |_| panic!("empty contour emitted a rectangle")));
        }
    }

    #[test]
    fn rectangular_center_is_one_inward_rounded_rectangle() {
        let mut rectangles = Vec::new();
        assert!(backdrop_rectangles(region(1.25, 2.75, 90.5, 70.5, 0.0),
            |rectangle| rectangles.push(rectangle)));
        assert_eq!(rectangles, vec![[2, 3, 89, 70]]);
    }

    #[test]
    fn every_emitted_cell_stays_inside_the_contour() {
        for value in [
            region(2.25, 3.75, 41.5, 31.5, 12.75),
            region(10.0, 10.0, 40.0, 40.0, 20.0),
            region(0.0, 0.0, 100.0, 80.0, 0.5),
        ] {
            let left = value.bounds.origin.x.0 as f64;
            let top = value.bounds.origin.y.0 as f64;
            let right = left + value.bounds.size.width.0 as f64;
            let bottom = top + value.bounds.size.height.0 as f64;
            let radius = value.radius.0 as f64;
            let mut rectangles = Vec::new();
            assert!(backdrop_rectangles(value, |rectangle| rectangles.push(rectangle)));
            for [x, y, width, height] in rectangles {
                assert!(width > 0 && height > 0);
                for (x, y) in [
                    (x, y), (x + width, y),
                    (x, y + height), (x + width, y + height),
                ] {
                    let x = x as f64;
                    let y = y as f64;
                    assert!(x >= left && x <= right && y >= top && y <= bottom);
                    let dx = (left + radius - x).max(x - (right - radius)).max(0.0);
                    let dy = (top + radius - y).max(y - (bottom - radius)).max(0.0);
                    assert!(dx * dx + dy * dy <= radius * radius + 1e-9);
                }
            }
        }
    }
}
