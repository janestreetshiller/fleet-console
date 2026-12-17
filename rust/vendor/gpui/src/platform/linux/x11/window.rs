use anyhow::{Context as _, anyhow};
use x11rb::connection::RequestConnection;

use crate::platform::blade::{BladeContext, BladeRenderer, BladeSurfaceConfig};
use crate::platform::linux::render_error::RenderError;
use crate::{
    AnyWindowHandle, Bounds, Decorations, DevicePixels, ForegroundExecutor, GpuSpecs, Modifiers,
    Pixels, PlatformAtlas, PlatformDisplay, PlatformInput, PlatformInputHandler, PlatformWindow,
    Point, PromptButton, PromptLevel, RequestFrameOptions, ResizeEdge, ScaledPixels, Scene, Size,
    Tiling, WindowAppearance, WindowBackgroundAppearance, WindowBounds, WindowControlArea,
    WindowDecorations, WindowKind, WindowParams, X11ClientStatePtr, px, size,
};

use blade_graphics as gpu;
use raw_window_handle as rwh;
use util::{ResultExt, maybe};
use x11rb::{
    connection::Connection,
    cookie::{Cookie, VoidCookie},
    errors::ConnectionError,
    properties::WmSizeHints,
    protocol::{
        sync,
        xinput::{self, ConnectionExt as _},
        xproto::{self, ClientMessageEvent, ConnectionExt, TranslateCoordinatesReply},
    },
    wrapper::ConnectionExt as _,
    xcb_ffi::XCBConnection,
};

use std::{
    cell::RefCell,
    ffi::{CStr, c_void},
    fmt::Display,
    num::NonZeroU32,
    ops::Div,
    ptr::NonNull,
    rc::Rc,
    sync::Arc,
};

#[path = "demanded_frame.rs"]
mod demanded_frame;
use super::{X11Display, XINPUT_ALL_DEVICE_GROUPS, XINPUT_ALL_DEVICES};

x11rb::atom_manager! {
    pub XcbAtoms: AtomsCookie {
        XA_ATOM,
        XdndAware,
        XdndStatus,
        XdndEnter,
        XdndLeave,
        XdndPosition,
        XdndSelection,
        XdndDrop,
        XdndFinished,
        XdndTypeList,
        XdndActionCopy,
        TextUriList: b"text/uri-list",
        UTF8_STRING,
        TEXT,
        STRING,
        TEXT_PLAIN_UTF8: b"text/plain;charset=utf-8",
        TEXT_PLAIN: b"text/plain",
        XDND_DATA,
        WM_PROTOCOLS,
        WM_DELETE_WINDOW,
        WM_CHANGE_STATE,
        WM_TRANSIENT_FOR,
        _NET_WM_PID,
        _NET_WM_NAME,
        _NET_WM_STATE,
        _NET_WM_STATE_MAXIMIZED_VERT,
        _NET_WM_STATE_MAXIMIZED_HORZ,
        _NET_WM_STATE_FULLSCREEN,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_STATE_FOCUSED,
        _NET_ACTIVE_WINDOW,
        _NET_CURRENT_DESKTOP,
        _NET_WORKAREA,
        _NET_WM_SYNC_REQUEST,
        _NET_WM_SYNC_REQUEST_COUNTER,
        _NET_WM_BYPASS_COMPOSITOR,
        _NET_WM_MOVERESIZE,
        _NET_MOVERESIZE_WINDOW,
        _NET_FRAME_EXTENTS,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_NOTIFICATION,
        _NET_WM_WINDOW_TYPE_DIALOG,
        _NET_WM_SYNC,
        _NET_SUPPORTED,
        _MOTIF_WM_HINTS,
        _GTK_SHOW_WINDOW_MENU,
        _GTK_FRAME_EXTENTS,
        _GTK_EDGE_CONSTRAINTS,
        _NET_CLIENT_LIST_STACKING,
    }
}

fn query_render_extent(
    xcb: &Rc<XCBConnection>,
    x_window: xproto::Window,
) -> anyhow::Result<gpu::Extent> {
    let reply = get_reply(|| "X11 GetGeometry failed.", xcb.get_geometry(x_window))?;
    Ok(gpu::Extent {
        width: reply.width as u32,
        height: reply.height as u32,
        depth: 1,
    })
}

/// GPUI placement uses the complete native frame; rendering uses the client.
/// Frame extents are native pixels, including on scaled or negative-origin displays.
fn outer_frame_bounds(
    client: Bounds<Pixels>,
    scale: f32,
    [left, right, top, bottom]: [u32; 4],
) -> Bounds<Pixels> {
    Bounds {
        origin: crate::point(
            client.origin.x - px(left as f32 / scale),
            client.origin.y - px(top as f32 / scale),
        ),
        size: size(
            client.size.width + px((f64::from(left) + f64::from(right)) as f32 / scale),
            client.size.height + px((f64::from(top) + f64::from(bottom)) as f32 / scale),
        ),
    }
}

/// ConfigureWindow positions are interpreted using WM_NORMAL_HINTS gravity,
/// not the root-relative client coordinates returned by TranslateCoordinates.
/// Respect that hint rather than changing it (and unrelated sizing policy).
fn configure_frame_bounds(
    [x, y, width, height]: [i32; 4],
    [left, right, top, bottom]: [u32; 4],
    gravity: xproto::Gravity,
) -> anyhow::Result<[i32; 4]> {
    let horizontal = i64::from(left) + i64::from(right);
    let vertical = i64::from(top) + i64::from(bottom);
    let (dx, dy) = match gravity {
        xproto::Gravity::NORTH_WEST => (0, 0),
        xproto::Gravity::STATIC => (i64::from(left), i64::from(top)),
        _ if horizontal == 0 && vertical == 0 => (0, 0),
        _ => anyhow::bail!("X11 placement needs an explicit-gravity request"),
    };
    let width = i64::from(width) - horizontal;
    let height = i64::from(height) - vertical;
    anyhow::ensure!(
        (1..=i64::from(u16::MAX)).contains(&width)
            && (1..=i64::from(u16::MAX)).contains(&height),
        "X11 frame bounds cannot contain the requested client dimensions"
    );
    Ok([
        i32::try_from(i64::from(x) + dx).context("X11 gravity-adjusted x overflows")?,
        i32::try_from(i64::from(y) + dy).context("X11 gravity-adjusted y overflows")?,
        width as i32,
        height as i32,
    ])
}

impl ResizeEdge {
    fn to_moveresize(self) -> u32 {
        match self {
            ResizeEdge::TopLeft => 0,
            ResizeEdge::Top => 1,
            ResizeEdge::TopRight => 2,
            ResizeEdge::Right => 3,
            ResizeEdge::BottomRight => 4,
            ResizeEdge::Bottom => 5,
            ResizeEdge::BottomLeft => 6,
            ResizeEdge::Left => 7,
        }
    }
}

#[derive(Debug)]
struct EdgeConstraints {
    top_tiled: bool,
    #[allow(dead_code)]
    top_resizable: bool,

    right_tiled: bool,
    #[allow(dead_code)]
    right_resizable: bool,

    bottom_tiled: bool,
    #[allow(dead_code)]
    bottom_resizable: bool,

    left_tiled: bool,
    #[allow(dead_code)]
    left_resizable: bool,
}

impl EdgeConstraints {
    fn from_atom(atom: u32) -> Self {
        EdgeConstraints {
            top_tiled: (atom & (1 << 0)) != 0,
            top_resizable: (atom & (1 << 1)) != 0,
            right_tiled: (atom & (1 << 2)) != 0,
            right_resizable: (atom & (1 << 3)) != 0,
            bottom_tiled: (atom & (1 << 4)) != 0,
            bottom_resizable: (atom & (1 << 5)) != 0,
            left_tiled: (atom & (1 << 6)) != 0,
            left_resizable: (atom & (1 << 7)) != 0,
        }
    }

    fn to_tiling(&self) -> Tiling {
        Tiling {
            top: self.top_tiled,
            right: self.right_tiled,
            bottom: self.bottom_tiled,
            left: self.left_tiled,
        }
    }
}

#[derive(Copy, Clone, Debug)]
struct Visual {
    id: xproto::Visualid,
    colormap: u32,
    depth: u8,
}

struct VisualSet {
    inherit: Visual,
    opaque: Option<Visual>,
    transparent: Option<Visual>,
    root: u32,
    black_pixel: u32,
}

fn find_visuals(xcb: &XCBConnection, screen_index: usize) -> VisualSet {
    let screen = &xcb.setup().roots[screen_index];
    let mut set = VisualSet {
        inherit: Visual {
            id: screen.root_visual,
            colormap: screen.default_colormap,
            depth: screen.root_depth,
        },
        opaque: None,
        transparent: None,
        root: screen.root,
        black_pixel: screen.black_pixel,
    };

    for depth_info in screen.allowed_depths.iter() {
        for visual_type in depth_info.visuals.iter() {
            let visual = Visual {
                id: visual_type.visual_id,
                colormap: 0,
                depth: depth_info.depth,
            };
            log::debug!(
                "Visual id: {}, class: {:?}, depth: {}, bits_per_value: {}, masks: 0x{:x} 0x{:x} 0x{:x}",
                visual_type.visual_id,
                visual_type.class,
                depth_info.depth,
                visual_type.bits_per_rgb_value,
                visual_type.red_mask,
                visual_type.green_mask,
                visual_type.blue_mask,
            );

            if (
                visual_type.red_mask,
                visual_type.green_mask,
                visual_type.blue_mask,
            ) != (0xFF0000, 0xFF00, 0xFF)
            {
                continue;
            }
            let color_mask = visual_type.red_mask | visual_type.green_mask | visual_type.blue_mask;
            let alpha_mask = color_mask as usize ^ ((1usize << depth_info.depth) - 1);

            if alpha_mask == 0 {
                if set.opaque.is_none() {
                    set.opaque = Some(visual);
                }
            } else {
                if set.transparent.is_none() {
                    set.transparent = Some(visual);
                }
            }
        }
    }

    set
}

struct RawWindow {
    connection: *mut c_void,
    screen_id: usize,
    window_id: u32,
    visual_id: u32,
}

#[derive(Default)]
pub struct Callbacks {
    request_frame: Option<Box<dyn FnMut(RequestFrameOptions)>>,
    input: Option<Box<dyn FnMut(PlatformInput) -> crate::DispatchEventResult>>,
    active_status_change: Option<Box<dyn FnMut(bool)>>,
    hovered_status_change: Option<Box<dyn FnMut(bool)>>,
    resize: Option<Box<dyn FnMut(Size<Pixels>, f32)>>,
    moved: Option<Box<dyn FnMut()>>,
    should_close: Option<Box<dyn FnMut() -> bool>>,
    close: Option<Box<dyn FnOnce()>>,
    appearance_changed: Option<Box<dyn FnMut()>>,
}

pub struct X11WindowState {
    pub destroyed: bool,
    registered: bool,
    x_screen_index: usize,
    x_visual_id: u32,
    client: X11ClientStatePtr,
    executor: ForegroundExecutor,
    atoms: XcbAtoms,
    x_root_window: xproto::Window,
    pub(crate) counter_id: sync::Counter,
    pub(crate) last_sync_counter: Option<sync::Int64>,
    bounds: Bounds<Pixels>,
    frame_extents: [u32; 4],
    scale_factor: f32,
    renderer: BladeRenderer,
    render_error: RenderError,
    display: Rc<dyn PlatformDisplay>,
    input_handler: Option<PlatformInputHandler>,
    appearance: WindowAppearance,
    background_appearance: WindowBackgroundAppearance,
    maximized_vertical: bool,
    maximized_horizontal: bool,
    hidden: bool,
    active: bool,
    hovered: bool,
    fullscreen: bool,
    client_side_decorations_supported: bool,
    decorations: WindowDecorations,
    edge_constraints: Option<EdgeConstraints>,
    pub handle: AnyWindowHandle,
    last_insets: [u32; 4],
    minimum_frame_request: Option<Size<Pixels>>,
    minimum_failed: bool,
}

impl X11WindowState {
    fn outer_bounds(&self) -> Bounds<Pixels> {
        outer_frame_bounds(self.bounds, self.scale_factor, self.frame_extents)
    }

    fn is_transparent(&self) -> bool {
        self.background_appearance != WindowBackgroundAppearance::Opaque
    }
}

#[derive(Clone)]
pub(crate) struct X11WindowStatePtr {
    pub state: Rc<RefCell<X11WindowState>>,
    pub(crate) callbacks: Rc<RefCell<Callbacks>>,
    xcb: Rc<XCBConnection>,
    pub(crate) x_window: xproto::Window,
}

impl rwh::HasWindowHandle for RawWindow {
    fn window_handle(&self) -> Result<rwh::WindowHandle<'_>, rwh::HandleError> {
        let Some(non_zero) = NonZeroU32::new(self.window_id) else {
            log::error!("RawWindow.window_id zero when getting window handle.");
            return Err(rwh::HandleError::Unavailable);
        };
        let mut handle = rwh::XcbWindowHandle::new(non_zero);
        handle.visual_id = NonZeroU32::new(self.visual_id);
        Ok(unsafe { rwh::WindowHandle::borrow_raw(handle.into()) })
    }
}
impl rwh::HasDisplayHandle for RawWindow {
    fn display_handle(&self) -> Result<rwh::DisplayHandle<'_>, rwh::HandleError> {
        let Some(non_zero) = NonNull::new(self.connection) else {
            log::error!("Null RawWindow.connection when getting display handle.");
            return Err(rwh::HandleError::Unavailable);
        };
        let handle = rwh::XcbDisplayHandle::new(Some(non_zero), self.screen_id as i32);
        Ok(unsafe { rwh::DisplayHandle::borrow_raw(handle.into()) })
    }
}

impl rwh::HasWindowHandle for X11Window {
    fn window_handle(&self) -> Result<rwh::WindowHandle<'_>, rwh::HandleError> {
        let state = self
            .0
            .state
            .try_borrow()
            .map_err(|_| rwh::HandleError::Unavailable)?;
        if state.destroyed {
            return Err(rwh::HandleError::Unavailable);
        }
        let id = NonZeroU32::new(self.0.x_window).ok_or(rwh::HandleError::Unavailable)?;
        let visual = NonZeroU32::new(state.x_visual_id).ok_or(rwh::HandleError::Unavailable)?;
        let mut handle = rwh::XcbWindowHandle::new(id);
        handle.visual_id = Some(visual);
        // SAFETY: fields refer to this live, owned XCB window and its selected visual.
        Ok(unsafe { rwh::WindowHandle::borrow_raw(handle.into()) })
    }
}
impl rwh::HasDisplayHandle for X11Window {
    fn display_handle(&self) -> Result<rwh::DisplayHandle<'_>, rwh::HandleError> {
        let state = self
            .0
            .state
            .try_borrow()
            .map_err(|_| rwh::HandleError::Unavailable)?;
        if state.destroyed {
            return Err(rwh::HandleError::Unavailable);
        }
        let connection =
            as_raw_xcb_connection::AsRawXcbConnection::as_raw_xcb_connection(&self.0.xcb);
        let connection = NonNull::new(connection.cast()).ok_or(rwh::HandleError::Unavailable)?;
        let screen =
            i32::try_from(state.x_screen_index).map_err(|_| rwh::HandleError::Unavailable)?;
        let handle = rwh::XcbDisplayHandle::new(Some(connection), screen);
        // SAFETY: the owned connection outlives this borrowed display handle.
        Ok(unsafe { rwh::DisplayHandle::borrow_raw(handle.into()) })
    }
}

pub(crate) fn xcb_flush(xcb: &XCBConnection) {
    xcb.flush()
        .map_err(handle_connection_error)
        .context("X11 flush failed")
        .log_err();
}

pub(crate) fn check_reply<E, F, C>(
    failure_context: F,
    result: Result<VoidCookie<'_, C>, ConnectionError>,
) -> anyhow::Result<()>
where
    E: Display + Send + Sync + 'static,
    F: FnOnce() -> E,
    C: RequestConnection,
{
    result
        .map_err(handle_connection_error)
        .and_then(|response| response.check().map_err(|reply_error| anyhow!(reply_error)))
        .with_context(failure_context)
}

pub(crate) fn get_reply<E, F, C, O>(
    failure_context: F,
    result: Result<Cookie<'_, C, O>, ConnectionError>,
) -> anyhow::Result<O>
where
    E: Display + Send + Sync + 'static,
    F: FnOnce() -> E,
    C: RequestConnection,
    O: x11rb::x11_utils::TryParse,
{
    result
        .map_err(handle_connection_error)
        .and_then(|response| response.reply().map_err(|reply_error| anyhow!(reply_error)))
        .with_context(failure_context)
}

/// Convert X11 connection errors to `anyhow::Error` and panic for unrecoverable errors.
pub(crate) fn handle_connection_error(err: ConnectionError) -> anyhow::Error {
    match err {
        ConnectionError::UnknownError => anyhow!("X11 connection: Unknown error"),
        ConnectionError::UnsupportedExtension => anyhow!("X11 connection: Unsupported extension"),
        ConnectionError::MaximumRequestLengthExceeded => {
            anyhow!("X11 connection: Maximum request length exceeded")
        }
        ConnectionError::FdPassingFailed => {
            panic!("X11 connection: File descriptor passing failed")
        }
        ConnectionError::ParseError(parse_error) => {
            anyhow!(parse_error).context("Parse error in X11 response")
        }
        ConnectionError::InsufficientMemory => panic!("X11 connection: Insufficient memory"),
        ConnectionError::IoError(err) => anyhow!(err).context("X11 connection: IOError"),
        _ => anyhow!(err),
    }
}

impl X11WindowState {
    pub fn new(
        handle: AnyWindowHandle,
        client: X11ClientStatePtr,
        executor: ForegroundExecutor,
        gpu_context: &BladeContext,
        params: WindowParams,
        xcb: &Rc<XCBConnection>,
        client_side_decorations_supported: bool,
        x_main_screen_index: usize,
        x_display_name: Option<&CStr>,
        x_window: xproto::Window,
        atoms: &XcbAtoms,
        scale_factor: f32,
        appearance: WindowAppearance,
        parent_window: Option<xproto::Window>,
    ) -> anyhow::Result<Self> {
        let x_screen_index = params
            .display_id
            .map_or(x_main_screen_index, |did| did.0 as usize);

        let visual_set = find_visuals(xcb, x_screen_index);

        let visual = match visual_set.transparent {
            Some(visual) => visual,
            None => {
                log::warn!("Unable to find a transparent visual",);
                visual_set.inherit
            }
        };
        log::info!("Using {:?}", visual);

        let colormap = if visual.colormap != 0 {
            visual.colormap
        } else {
            let id = xcb.generate_id()?;
            log::info!("Creating colormap {}", id);
            check_reply(
                || format!("X11 CreateColormap failed. id: {}", id),
                xcb.create_colormap(xproto::ColormapAlloc::NONE, id, visual_set.root, visual.id),
            )?;
            id
        };

        let win_aux = xproto::CreateWindowAux::new()
            // https://stackoverflow.com/questions/43218127/x11-xlib-xcb-creating-a-window-requires-border-pixel-if-specifying-colormap-wh
            .border_pixel(visual_set.black_pixel)
            .colormap(colormap)
            .event_mask(
                xproto::EventMask::EXPOSURE
                    | xproto::EventMask::STRUCTURE_NOTIFY
                    | xproto::EventMask::FOCUS_CHANGE
                    | xproto::EventMask::KEY_PRESS
                    | xproto::EventMask::KEY_RELEASE
                    | xproto::EventMask::PROPERTY_CHANGE
                    | xproto::EventMask::VISIBILITY_CHANGE,
            );

        let mut bounds = params.bounds.to_device_pixels(scale_factor);
        if bounds.size.width.0 == 0 || bounds.size.height.0 == 0 {
            log::warn!(
                "Window bounds contain a zero value. height={}, width={}. Falling back to defaults.",
                bounds.size.height.0,
                bounds.size.width.0
            );
            bounds.size.width = 800.into();
            bounds.size.height = 600.into();
        }

        check_reply(
            || {
                format!(
                    "X11 CreateWindow failed. depth: {}, x_window: {}, visual_set.root: {}, bounds.origin.x.0: {}, bounds.origin.y.0: {}, bounds.size.width.0: {}, bounds.size.height.0: {}",
                    visual.depth,
                    x_window,
                    visual_set.root,
                    bounds.origin.x.0 + 2,
                    bounds.origin.y.0,
                    bounds.size.width.0,
                    bounds.size.height.0
                )
            },
            xcb.create_window(
                visual.depth,
                x_window,
                visual_set.root,
                (bounds.origin.x.0 + 2) as i16,
                bounds.origin.y.0 as i16,
                bounds.size.width.0 as u16,
                bounds.size.height.0 as u16,
                0,
                xproto::WindowClass::INPUT_OUTPUT,
                visual.id,
                &win_aux,
            ),
        )?;

        // Collect errors during setup, so that window can be destroyed on failure.
        let setup_result = maybe!({
            let pid = std::process::id();
            check_reply(
                || "X11 ChangeProperty for _NET_WM_PID failed.",
                xcb.change_property32(
                    xproto::PropMode::REPLACE,
                    x_window,
                    atoms._NET_WM_PID,
                    xproto::AtomEnum::CARDINAL,
                    &[pid],
                ),
            )?;

            if let Some(size) = params.window_min_size {
                let mut size_hints = WmSizeHints::new();
                let min_size = (size.width.0 as i32, size.height.0 as i32);
                size_hints.min_size = Some(min_size);
                check_reply(
                    || {
                        format!(
                            "X11 change of WM_SIZE_HINTS failed. min_size: {:?}",
                            min_size
                        )
                    },
                    size_hints.set_normal_hints(xcb, x_window),
                )?;
            }

            let reply = get_reply(|| "X11 GetGeometry failed.", xcb.get_geometry(x_window))?;
            if reply.x == 0 && reply.y == 0 {
                bounds.origin.x.0 += 2;
                // Work around a bug where our rendered content appears
                // outside the window bounds when opened at the default position
                // (14px, 49px on X + Gnome + Ubuntu 22).
                let x = bounds.origin.x.0;
                let y = bounds.origin.y.0;
                check_reply(
                    || format!("X11 ConfigureWindow failed. x: {}, y: {}", x, y),
                    xcb.configure_window(x_window, &xproto::ConfigureWindowAux::new().x(x).y(y)),
                )?;
            }
            if let Some(titlebar) = params.titlebar
                && let Some(title) = titlebar.title
            {
                check_reply(
                    || "X11 ChangeProperty8 on window title failed.",
                    xcb.change_property8(
                        xproto::PropMode::REPLACE,
                        x_window,
                        xproto::AtomEnum::WM_NAME,
                        xproto::AtomEnum::STRING,
                        title.as_bytes(),
                    ),
                )?;
            }

            if params.kind == WindowKind::PopUp {
                check_reply(
                    || "X11 ChangeProperty32 setting window type for pop-up failed.",
                    xcb.change_property32(
                        xproto::PropMode::REPLACE,
                        x_window,
                        atoms._NET_WM_WINDOW_TYPE,
                        xproto::AtomEnum::ATOM,
                        &[atoms._NET_WM_WINDOW_TYPE_NOTIFICATION],
                    ),
                )?;
            }

            if params.kind == WindowKind::Floating {
                if let Some(parent_window) = parent_window {
                    // WM_TRANSIENT_FOR hint indicating the main application window. For floating windows, we set
                    // a parent window (WM_TRANSIENT_FOR) such that the window manager knows where to
                    // place the floating window in relation to the main window.
                    // https://specifications.freedesktop.org/wm-spec/1.4/ar01s05.html
                    check_reply(
                        || "X11 ChangeProperty32 setting WM_TRANSIENT_FOR for floating window failed.",
                        xcb.change_property32(
                            xproto::PropMode::REPLACE,
                            x_window,
                            atoms.WM_TRANSIENT_FOR,
                            xproto::AtomEnum::WINDOW,
                            &[parent_window],
                        ),
                    )?;
                }

                // _NET_WM_WINDOW_TYPE_DIALOG indicates that this is a dialog (floating) window
                // https://specifications.freedesktop.org/wm-spec/1.4/ar01s05.html
                check_reply(
                    || "X11 ChangeProperty32 setting window type for floating window failed.",
                    xcb.change_property32(
                        xproto::PropMode::REPLACE,
                        x_window,
                        atoms._NET_WM_WINDOW_TYPE,
                        xproto::AtomEnum::ATOM,
                        &[atoms._NET_WM_WINDOW_TYPE_DIALOG],
                    ),
                )?;
            }

            check_reply(
                || "X11 ChangeProperty32 setting protocols failed.",
                xcb.change_property32(
                    xproto::PropMode::REPLACE,
                    x_window,
                    atoms.WM_PROTOCOLS,
                    xproto::AtomEnum::ATOM,
                    &[atoms.WM_DELETE_WINDOW, atoms._NET_WM_SYNC_REQUEST],
                ),
            )?;

            get_reply(
                || "X11 sync protocol initialize failed.",
                sync::initialize(xcb, 3, 1),
            )?;
            let sync_request_counter = xcb.generate_id()?;
            check_reply(
                || "X11 sync CreateCounter failed.",
                sync::create_counter(xcb, sync_request_counter, sync::Int64 { lo: 0, hi: 0 }),
            )?;

            check_reply(
                || "X11 ChangeProperty32 setting sync request counter failed.",
                xcb.change_property32(
                    xproto::PropMode::REPLACE,
                    x_window,
                    atoms._NET_WM_SYNC_REQUEST_COUNTER,
                    xproto::AtomEnum::CARDINAL,
                    &[sync_request_counter],
                ),
            )?;

            check_reply(
                || "X11 XiSelectEvents failed.",
                xcb.xinput_xi_select_events(
                    x_window,
                    &[xinput::EventMask {
                        deviceid: XINPUT_ALL_DEVICE_GROUPS,
                        mask: vec![
                            xinput::XIEventMask::MOTION
                                | xinput::XIEventMask::BUTTON_PRESS
                                | xinput::XIEventMask::BUTTON_RELEASE
                                | xinput::XIEventMask::ENTER
                                | xinput::XIEventMask::LEAVE,
                        ],
                    }],
                ),
            )?;

            check_reply(
                || "X11 XiSelectEvents for device changes failed.",
                xcb.xinput_xi_select_events(
                    x_window,
                    &[xinput::EventMask {
                        deviceid: XINPUT_ALL_DEVICES,
                        mask: vec![
                            xinput::XIEventMask::HIERARCHY | xinput::XIEventMask::DEVICE_CHANGED,
                        ],
                    }],
                ),
            )?;

            xcb_flush(xcb);

            let renderer = {
                let raw_window = RawWindow {
                    connection: as_raw_xcb_connection::AsRawXcbConnection::as_raw_xcb_connection(
                        xcb,
                    ) as *mut _,
                    screen_id: x_screen_index,
                    window_id: x_window,
                    visual_id: visual.id,
                };
                let config = BladeSurfaceConfig {
                    can_scale: false,
                    // Note: this has to be done after the GPU init, or otherwise
                    // the sizes are immediately invalidated.
                    size: query_render_extent(xcb, x_window)?,
                    // The first swapchain must already match the requested
                    // alpha mode; an appearance update cannot repair a failed
                    // opaque surface on an alpha-only X11 visual.
                    transparent: params.window_background != WindowBackgroundAppearance::Opaque,
                };
                BladeRenderer::new(gpu_context, &raw_window, config)?
            };

            let display = Rc::new(X11Display::new(
                xcb,
                scale_factor,
                x_screen_index,
                x_main_screen_index,
                x_display_name,
            )?);

            Ok(Self {
                registered: false,
                x_screen_index,
                x_visual_id: visual.id,
                client,
                executor,
                display,
                x_root_window: visual_set.root,
                bounds: bounds.to_pixels(scale_factor),
                frame_extents: [0; 4],
                scale_factor,
                renderer,
                render_error: RenderError::new(x_window),
                atoms: *atoms,
                input_handler: None,
                active: false,
                hovered: false,
                fullscreen: false,
                maximized_vertical: false,
                maximized_horizontal: false,
                hidden: false,
                appearance,
                handle,
                background_appearance: params.window_background,
                destroyed: false,
                client_side_decorations_supported,
                decorations: WindowDecorations::Server,
                last_insets: [0, 0, 0, 0],
                minimum_frame_request: None,
                minimum_failed: false,
                edge_constraints: None,
                counter_id: sync_request_counter,
                last_sync_counter: None,
            })
        });

        if setup_result.is_err() {
            check_reply(
                || "X11 DestroyWindow failed while cleaning it up after setup failure.",
                xcb.destroy_window(x_window),
            )?;
            xcb_flush(xcb);
        }

        setup_result
    }

    fn content_size(&self) -> Size<Pixels> {
        let size = self.renderer.viewport_size();
        Size {
            width: size.width.into(),
            height: size.height.into(),
        }
    }
}

pub(crate) struct X11Window(pub X11WindowStatePtr, crate::NativeWindowCleanup);

impl Drop for X11Window {
    fn drop(&mut self) {
        self.1.before_destroy();
        let mut state = self.0.state.borrow_mut();
        // The renderer is no longer usable even if the X11 destroy request fails.
        state.destroyed = true;
        state.renderer.destroy();

        let destroy_x_window = maybe!({
            check_reply(
                || "X11 DestroyWindow failure.",
                self.0.xcb.destroy_window(self.0.x_window),
            )?;
            xcb_flush(&self.0.xcb);

            anyhow::Ok(())
        })
        .log_err();

        if destroy_x_window.is_some() {
            // Filter any remaining X11 events after native destruction.
            if state.registered {
                let this_ptr = self.0.clone();
                let client_ptr = state.client.clone();
                state
                    .executor
                    .spawn(async move {
                        this_ptr.close();
                        client_ptr.drop_window(this_ptr.x_window);
                    })
                    .detach();
            }
        }

        drop(state);
    }
}

enum WmHintPropertyState {
    // Remove = 0,
    // Add = 1,
    Toggle = 2,
}

impl X11Window {
    pub fn new(
        handle: AnyWindowHandle,
        client: X11ClientStatePtr,
        executor: ForegroundExecutor,
        gpu_context: &BladeContext,
        params: WindowParams,
        xcb: &Rc<XCBConnection>,
        client_side_decorations_supported: bool,
        x_main_screen_index: usize,
        x_display_name: Option<&CStr>,
        x_window: xproto::Window,
        atoms: &XcbAtoms,
        scale_factor: f32,
        appearance: WindowAppearance,
        parent_window: Option<xproto::Window>,
    ) -> anyhow::Result<Self> {
        let native_initializer = params.native_initializer.clone();
        let ptr = X11WindowStatePtr {
            state: Rc::new(RefCell::new(X11WindowState::new(
                handle,
                client,
                executor,
                gpu_context,
                params,
                xcb,
                client_side_decorations_supported,
                x_main_screen_index,
                x_display_name,
                x_window,
                atoms,
                scale_factor,
                appearance,
                parent_window,
            )?)),
            callbacks: Rc::new(RefCell::new(Callbacks::default())),
            xcb: xcb.clone(),
            x_window,
        };

        let window = Self(
            ptr,
            crate::NativeWindowCleanup::new(handle.window_id(), native_initializer.clone()),
        );
        let state = window.0.state.borrow_mut();
        window.0.set_wm_properties(state)?;
        let mut native_initialization =
            crate::NativeWindowInitializerGuard::new(handle.window_id(), native_initializer);
        native_initialization.initialize(&window)?;
        native_initialization.commit();

        Ok(window)
    }

    pub(crate) fn mark_registered(&self) {
        self.0.state.borrow_mut().registered = true;
    }

    fn set_wm_hints<C: Display + Send + Sync + 'static, F: FnOnce() -> C>(
        &self,
        failure_context: F,
        wm_hint_property_state: WmHintPropertyState,
        prop1: u32,
        prop2: u32,
    ) -> anyhow::Result<()> {
        let state = self.0.state.borrow();
        let message = ClientMessageEvent::new(
            32,
            self.0.x_window,
            state.atoms._NET_WM_STATE,
            [wm_hint_property_state as u32, prop1, prop2, 1, 0],
        );
        check_reply(
            failure_context,
            self.0.xcb.send_event(
                false,
                state.x_root_window,
                xproto::EventMask::SUBSTRUCTURE_REDIRECT | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
                message,
            ),
        )?;
        xcb_flush(&self.0.xcb);
        Ok(())
    }

    fn get_root_position(
        &self,
        position: Point<Pixels>,
    ) -> anyhow::Result<TranslateCoordinatesReply> {
        let state = self.0.state.borrow();
        get_reply(
            || "X11 TranslateCoordinates failed.",
            self.0.xcb.translate_coordinates(
                self.0.x_window,
                state.x_root_window,
                (position.x.0 * state.scale_factor) as i16,
                (position.y.0 * state.scale_factor) as i16,
            ),
        )
    }

    fn send_moveresize(&self, flag: u32) -> anyhow::Result<()> {
        let state = self.0.state.borrow();

        check_reply(
            || "X11 UngrabPointer before move/resize of window failed.",
            self.0.xcb.ungrab_pointer(x11rb::CURRENT_TIME),
        )?;

        let pointer = get_reply(
            || "X11 QueryPointer before move/resize of window failed.",
            self.0.xcb.query_pointer(self.0.x_window),
        )?;
        let message = ClientMessageEvent::new(
            32,
            self.0.x_window,
            state.atoms._NET_WM_MOVERESIZE,
            [
                pointer.root_x as u32,
                pointer.root_y as u32,
                flag,
                0, // Left mouse button
                0,
            ],
        );
        check_reply(
            || "X11 SendEvent to move/resize window failed.",
            self.0.xcb.send_event(
                false,
                state.x_root_window,
                xproto::EventMask::SUBSTRUCTURE_REDIRECT | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
                message,
            ),
        )?;

        xcb_flush(&self.0.xcb);
        Ok(())
    }
}

impl X11WindowStatePtr {
    pub fn should_close(&self) -> bool {
        let mut cb = self.callbacks.borrow_mut();
        if let Some(mut should_close) = cb.should_close.take() {
            let result = (should_close)();
            cb.should_close = Some(should_close);
            result
        } else {
            true
        }
    }

    pub fn property_notify(&self, event: xproto::PropertyNotifyEvent) -> anyhow::Result<()> {
        let mut state = self.state.borrow_mut();
        if event.atom == state.atoms._NET_WM_STATE {
            self.set_wm_properties(state)?;
        } else if event.atom == state.atoms._NET_FRAME_EXTENTS {
            let requested = state.minimum_frame_request;
            drop(state);
            if let Some(requested) = requested
                && let Err(error) = self.apply_minimum_frame(requested)
            {
                self.state.borrow_mut().minimum_failed = true;
                return Err(error);
            }
            // Decorations can change without a client ConfigureNotify. Keep
            // client-local input/content geometry separate from the outer frame.
            self.observe_bounds()?;
        } else if event.atom == state.atoms._GTK_EDGE_CONSTRAINTS {
            self.set_edge_constraints(state)?;
        }
        Ok(())
    }

    fn frame_extents(&self) -> anyhow::Result<Option<[u32; 4]>> {
        let state = self.state.borrow();
        anyhow::ensure!(!state.destroyed, "native X11 window owner is closed");
        let atom = state.atoms._NET_FRAME_EXTENTS;
        drop(state);
        let reply = get_reply(
            || "X11 frame extents read failed",
            self.xcb
                .get_property(false, self.x_window, atom, xproto::AtomEnum::CARDINAL, 0, 4),
        )?;
        // Before the WM manages the window, no native frame is known yet.
        // PropertyNotify refreshes the observation once it publishes extents.
        if reply.type_ == u32::from(xproto::AtomEnum::NONE) {
            return Ok(None);
        }
        anyhow::ensure!(
            reply.type_ == u32::from(xproto::AtomEnum::CARDINAL)
                && reply.format == 32
                && reply.value_len == 4
                && reply.bytes_after == 0
                && reply.value.len() == 16,
            "X11 outer-frame conversion requires four current native frame extents"
        );
        let mut words = reply.value32().context("invalid X11 frame extents format")?;
        Ok(Some(std::array::from_fn(|_| words.next().unwrap())))
    }

    fn minimum_frame_extents(&self) -> anyhow::Result<[u32; 4]> {
        self.frame_extents()?
            .context("X11 outer-frame conversion requires current native frame extents")
    }

    fn minimum_normal_hints(&self) -> anyhow::Result<Vec<u32>> {
        let reply = get_reply(
            || "X11 normal hints read failed",
            self.xcb.get_property(
                false,
                self.x_window,
                xproto::AtomEnum::WM_NORMAL_HINTS,
                xproto::AtomEnum::WM_SIZE_HINTS,
                0,
                18,
            ),
        )?;
        if reply.type_ == u32::from(xproto::AtomEnum::NONE) {
            return Ok(Vec::new());
        }
        anyhow::ensure!(
            reply.type_ == u32::from(xproto::AtomEnum::WM_SIZE_HINTS)
                && reply.format == 32
                && reply.bytes_after == 0
                && (15..=18).contains(&reply.value_len)
                && reply.value.len() == reply.value_len as usize * 4,
            "invalid or oversized X11 normal hints"
        );
        Ok(reply
            .value32()
            .context("invalid X11 normal hint format")?
            .collect())
    }

    fn apply_minimum_frame(&self, size: Size<Pixels>) -> anyhow::Result<()> {
        let state = self.state.borrow();
        anyhow::ensure!(!state.destroyed, "native X11 window owner is closed");
        anyhow::ensure!(
            !state.minimum_failed,
            "native minimum hint previously failed validation"
        );
        let scale = state.scale_factor;
        drop(state);
        let extents = self.minimum_frame_extents()?;
        let client = crate::platform::window_minimum::client_from_frame(size, scale, extents)?;
        let words =
            crate::platform::window_minimum::patch_icccm(self.minimum_normal_hints()?, client)?;
        check_reply(
            || "X11 minimum frame hint write failed",
            self.xcb.change_property32(
                xproto::PropMode::REPLACE,
                self.x_window,
                xproto::AtomEnum::WM_NORMAL_HINTS,
                xproto::AtomEnum::WM_SIZE_HINTS,
                &words,
            ),
        )?;
        self.xcb.flush()?;
        anyhow::ensure!(
            self.minimum_normal_hints()? == words,
            "native minimum hint readback disagrees with complete requested hints"
        );
        anyhow::ensure!(
            self.minimum_frame_extents()? == extents && self.state.borrow().scale_factor == scale,
            "native frame extents/scale changed during minimum hint update"
        );
        self.state.borrow_mut().minimum_frame_request = Some(size);
        Ok(())
    }

    fn set_edge_constraints(
        &self,
        mut state: std::cell::RefMut<X11WindowState>,
    ) -> anyhow::Result<()> {
        let reply = get_reply(
            || "X11 GetProperty for _GTK_EDGE_CONSTRAINTS failed.",
            self.xcb.get_property(
                false,
                self.x_window,
                state.atoms._GTK_EDGE_CONSTRAINTS,
                xproto::AtomEnum::CARDINAL,
                0,
                4,
            ),
        )?;

        if reply.value_len != 0 {
            if let Ok(bytes) = reply.value[0..4].try_into() {
                let atom = u32::from_ne_bytes(bytes);
                let edge_constraints = EdgeConstraints::from_atom(atom);
                state.edge_constraints.replace(edge_constraints);
            } else {
                log::error!("Failed to parse GTK_EDGE_CONSTRAINTS");
            }
        }

        Ok(())
    }

    fn set_wm_properties(
        &self,
        mut state: std::cell::RefMut<X11WindowState>,
    ) -> anyhow::Result<()> {
        let reply = get_reply(
            || "X11 GetProperty for _NET_WM_STATE failed.",
            self.xcb.get_property(
                false,
                self.x_window,
                state.atoms._NET_WM_STATE,
                xproto::AtomEnum::ATOM,
                0,
                u32::MAX,
            ),
        )?;

        let atoms = reply
            .value
            .chunks_exact(4)
            .map(|chunk| u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));

        state.active = false;
        state.fullscreen = false;
        state.maximized_vertical = false;
        state.maximized_horizontal = false;
        state.hidden = false;

        for atom in atoms {
            if atom == state.atoms._NET_WM_STATE_FOCUSED {
                state.active = true;
            } else if atom == state.atoms._NET_WM_STATE_FULLSCREEN {
                state.fullscreen = true;
            } else if atom == state.atoms._NET_WM_STATE_MAXIMIZED_VERT {
                state.maximized_vertical = true;
            } else if atom == state.atoms._NET_WM_STATE_MAXIMIZED_HORZ {
                state.maximized_horizontal = true;
            } else if atom == state.atoms._NET_WM_STATE_HIDDEN {
                state.hidden = true;
            }
        }

        Ok(())
    }

    pub fn close(&self) {
        let mut callbacks = self.callbacks.borrow_mut();
        if let Some(fun) = callbacks.close.take() {
            fun()
        }
    }

    pub fn refresh(&self, request_frame_options: RequestFrameOptions) {
        Self::request_frame(&self.state, &self.callbacks, request_frame_options);
    }

    fn request_frame(
        state: &RefCell<X11WindowState>,
        callbacks: &RefCell<Callbacks>,
        options: RequestFrameOptions,
    ) -> demanded_frame::Delivery {
        let Ok(owner) = state.try_borrow() else {
            return demanded_frame::Delivery::Retry;
        };
        if owner.destroyed {
            return demanded_frame::Delivery::Complete;
        }
        drop(owner);
        let Ok(mut callbacks_guard) = callbacks.try_borrow_mut() else {
            return demanded_frame::Delivery::Retry;
        };
        let Some(mut callback) = callbacks_guard.request_frame.take() else {
            // Callback installation or another frame may still be in progress.
            return demanded_frame::Delivery::Retry;
        };
        drop(callbacks_guard);
        // Normal drawing, next-frame callbacks and close all reenter the native
        // window. Hold neither window state nor callback storage across them.
        callback(options);
        if !state.borrow().destroyed {
            let mut callbacks = callbacks.borrow_mut();
            if callbacks.request_frame.is_none() {
                callbacks.request_frame = Some(callback);
            }
        }
        demanded_frame::Delivery::Complete
    }

    pub fn handle_input(&self, input: PlatformInput) {
        if let Some(ref mut fun) = self.callbacks.borrow_mut().input
            && !fun(input.clone()).propagate
        {
            return;
        }
        if let PlatformInput::KeyDown(event) = input {
            // only allow shift modifier when inserting text
            if event.keystroke.modifiers.is_subset_of(&Modifiers::shift()) {
                let mut state = self.state.borrow_mut();
                if let Some(mut input_handler) = state.input_handler.take() {
                    if let Some(key_char) = &event.keystroke.key_char {
                        drop(state);
                        input_handler.replace_text_in_range(None, key_char);
                        state = self.state.borrow_mut();
                    }
                    state.input_handler = Some(input_handler);
                }
            }
        }
    }

    pub fn handle_ime_commit(&self, text: String) {
        let mut state = self.state.borrow_mut();
        if let Some(mut input_handler) = state.input_handler.take() {
            drop(state);
            input_handler.replace_text_in_range(None, &text);
            let mut state = self.state.borrow_mut();
            state.input_handler = Some(input_handler);
        }
    }

    pub fn handle_ime_preedit(&self, text: String) {
        let mut state = self.state.borrow_mut();
        if let Some(mut input_handler) = state.input_handler.take() {
            drop(state);
            input_handler.replace_and_mark_text_in_range(None, &text, None);
            let mut state = self.state.borrow_mut();
            state.input_handler = Some(input_handler);
        }
    }

    pub fn handle_ime_unmark(&self) {
        let mut state = self.state.borrow_mut();
        if let Some(mut input_handler) = state.input_handler.take() {
            drop(state);
            input_handler.unmark_text();
            let mut state = self.state.borrow_mut();
            state.input_handler = Some(input_handler);
        }
    }

    pub fn handle_ime_delete(&self) {
        let mut state = self.state.borrow_mut();
        if let Some(mut input_handler) = state.input_handler.take() {
            drop(state);
            if let Some(marked) = input_handler.marked_text_range() {
                input_handler.replace_text_in_range(Some(marked), "");
            }
            let mut state = self.state.borrow_mut();
            state.input_handler = Some(input_handler);
        }
    }

    pub fn get_ime_area(&self) -> Option<Bounds<ScaledPixels>> {
        let mut state = self.state.borrow_mut();
        let scale_factor = state.scale_factor;
        let mut bounds: Option<Bounds<Pixels>> = None;
        if let Some(mut input_handler) = state.input_handler.take() {
            drop(state);
            if let Some(selection) = input_handler.selected_text_range(true) {
                bounds = input_handler.bounds_for_range(selection.range);
            }
            let mut state = self.state.borrow_mut();
            state.input_handler = Some(input_handler);
        };
        bounds.map(|b| b.scale(scale_factor))
    }

    pub fn set_bounds(&self, _bounds: Bounds<i32>) -> anyhow::Result<()> {
        self.observe_bounds()
    }

    fn observe_bounds(&self) -> anyhow::Result<()> {
        let extents = self.frame_extents()?.unwrap_or_default();
        let resize_args;
        let is_move;
        {
            let mut state = self.state.borrow_mut();
            anyhow::ensure!(!state.destroyed, "cannot observe a destroyed X11 window");
            let previous_bounds = state.outer_bounds();
            // ConfigureNotify can use reparented coordinates, especially during
            // a combined move/resize. Query the live window-to-root translation
            // instead of keeping the old origin or accepting the requested one.
            // Read dimensions live too: queued events may describe older sizes.
            let geometry = get_reply(
                || "X11 observed bounds geometry failed.",
                self.xcb.get_geometry(self.x_window),
            )?;
            let position = get_reply(
                || "X11 observed bounds translation failed.",
                self.xcb
                    .translate_coordinates(self.x_window, state.x_root_window, 0, 0),
            )?;
            anyhow::ensure!(
                position.same_screen,
                "X11 observed bounds are on another screen"
            );
            let bounds = Bounds {
                origin: crate::point(
                    px(f32::from(position.dst_x) / state.scale_factor),
                    px(f32::from(position.dst_y) / state.scale_factor),
                ),
                size: size(
                    px(f32::from(geometry.width) / state.scale_factor),
                    px(f32::from(geometry.height) / state.scale_factor),
                ),
            };
            state.bounds = bounds;
            state.frame_extents = extents;
            is_move = state.outer_bounds().origin != previous_bounds.origin;

            let result = state.renderer.update_drawable_size(size(
                DevicePixels(i32::from(geometry.width)),
                DevicePixels(i32::from(geometry.height)),
            ));
            let executor = state.executor.clone();
            state.render_error.handle(result, &executor);
            resize_args = Some((state.content_size(), state.scale_factor));
            if let Some(value) = state.last_sync_counter.take() {
                check_reply(
                    || "X11 sync SetCounter failed.",
                    sync::set_counter(&self.xcb, state.counter_id, value),
                )?;
            }
        }

        let mut callbacks = self.callbacks.borrow_mut();
        if let Some((content_size, scale_factor)) = resize_args
            && let Some(ref mut fun) = callbacks.resize
        {
            fun(content_size, scale_factor)
        }

        if is_move && let Some(ref mut fun) = callbacks.moved {
            fun();
        }

        Ok(())
    }

    pub(super) fn work_area_changed(&self) {
        if let Some(callback) = self.callbacks.borrow_mut().moved.as_mut() {
            callback();
        }
    }

    pub fn set_active(&self, focus: bool) {
        if let Some(ref mut fun) = self.callbacks.borrow_mut().active_status_change {
            fun(focus);
        }
    }

    pub fn set_hovered(&self, focus: bool) {
        if let Some(ref mut fun) = self.callbacks.borrow_mut().hovered_status_change {
            fun(focus);
        }
    }

    pub fn set_appearance(&mut self, appearance: WindowAppearance) {
        let mut state = self.state.borrow_mut();
        state.appearance = appearance;
        let is_transparent = state.is_transparent();
        let result = state.renderer.update_transparency(is_transparent);
        let executor = state.executor.clone();
        state.render_error.handle(result, &executor);
        state.appearance = appearance;
        drop(state);
        let mut callbacks = self.callbacks.borrow_mut();
        if let Some(ref mut fun) = callbacks.appearance_changed {
            (fun)()
        }
    }
}

impl PlatformWindow for X11Window {
    fn bounds(&self) -> Bounds<Pixels> {
        self.0.state.borrow().outer_bounds()
    }

    fn is_maximized(&self) -> bool {
        let state = self.0.state.borrow();

        // A maximized window that gets minimized will still retain its maximized state.
        !state.hidden && state.maximized_vertical && state.maximized_horizontal
    }

    fn window_bounds(&self) -> WindowBounds {
        let state = self.0.state.borrow();
        if self.is_maximized() {
            WindowBounds::Maximized(state.outer_bounds())
        } else {
            WindowBounds::Windowed(state.outer_bounds())
        }
    }

    fn inner_window_bounds(&self) -> WindowBounds {
        let state = self.0.state.borrow();
        if self.is_maximized() {
            WindowBounds::Maximized(state.bounds)
        } else {
            let mut bounds = state.bounds;
            let [left, right, top, bottom] = state.last_insets;

            let [left, right, top, bottom] = [
                Pixels((left as f32) / state.scale_factor),
                Pixels((right as f32) / state.scale_factor),
                Pixels((top as f32) / state.scale_factor),
                Pixels((bottom as f32) / state.scale_factor),
            ];

            bounds.origin.x += left;
            bounds.origin.y += top;
            bounds.size.width -= left + right;
            bounds.size.height -= top + bottom;

            WindowBounds::Windowed(bounds)
        }
    }

    fn content_size(&self) -> Size<Pixels> {
        // We divide by the scale factor here because this value is queried to determine how much to draw,
        // but it will be multiplied later by the scale to adjust for scaling.
        let state = self.0.state.borrow();
        state
            .content_size()
            .map(|size| size.div(state.scale_factor))
    }

    fn resize(&mut self, size: Size<Pixels>) {
        let state = self.0.state.borrow();
        let size = size.to_device_pixels(state.scale_factor);
        let width = size.width.0 as u32;
        let height = size.height.0 as u32;

        check_reply(
            || {
                format!(
                    "X11 ConfigureWindow failed. width: {}, height: {}",
                    width, height
                )
            },
            self.0.xcb.configure_window(
                self.0.x_window,
                &xproto::ConfigureWindowAux::new()
                    .width(width)
                    .height(height),
            ),
        )
        .log_err();
        xcb_flush(&self.0.xcb);
    }

    fn request_bounds(&mut self, bounds: Bounds<Pixels>) -> anyhow::Result<()> {
        let state = self.0.state.borrow();
        anyhow::ensure!(!state.destroyed, "native X11 window owner is closed");
        anyhow::ensure!(
            !state.fullscreen && !state.maximized_horizontal && !state.maximized_vertical,
            "cannot position a fullscreen or maximized X11 window"
        );
        let bounds =
            crate::platform::window_placement::device_rect(bounds, state.scale_factor)?;
        drop(state);
        let extents = self.0.frame_extents()?.unwrap_or_default();
        let hints = WmSizeHints::get_normal_hints(&*self.0.xcb, self.0.x_window)?
            .reply()
            .context("X11 placement normal hints read failed")?;
        let gravity = hints
            .and_then(|hints| hints.win_gravity)
            .unwrap_or(xproto::Gravity::NORTH_WEST);
        if gravity != xproto::Gravity::NORTH_WEST
            && gravity != xproto::Gravity::STATIC
            && extents != [0; 4]
        {
            // Center/edge gravity interpretation differs between WMs. EWMH
            // selects NorthWest for this request without rewriting the owner's
            // complete WM_NORMAL_HINTS, including its minimum-size policy.
            let state = self.0.state.borrow();
            let supported = get_reply(
                || "X11 placement protocol read failed.",
                self.0.xcb.get_property(
                    false,
                    state.x_root_window,
                    state.atoms._NET_SUPPORTED,
                    xproto::AtomEnum::ATOM,
                    0,
                    u32::MAX,
                ),
            )?;
            anyhow::ensure!(
                supported.value32().is_some_and(|mut atoms| {
                    atoms.any(|atom| atom == state.atoms._NET_MOVERESIZE_WINDOW)
                }),
                "X11 window manager cannot position this window with explicit gravity"
            );
            let [x, y, width, height] =
                configure_frame_bounds(bounds, extents, xproto::Gravity::NORTH_WEST)?;
            let message = ClientMessageEvent::new(
                32,
                self.0.x_window,
                state.atoms._NET_MOVERESIZE_WINDOW,
                [
                    u32::from(xproto::Gravity::NORTH_WEST) | (0xf << 8) | (1 << 12),
                    x as u32,
                    y as u32,
                    width as u32,
                    height as u32,
                ],
            );
            check_reply(
                || "X11 explicit-gravity bounds request failed.",
                self.0.xcb.send_event(
                    false,
                    state.x_root_window,
                    xproto::EventMask::SUBSTRUCTURE_REDIRECT | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
                    message,
                ),
            )?;
            self.0.xcb.flush()?;
            return Ok(());
        }
        let [x, y, width, height] = configure_frame_bounds(bounds, extents, gravity)?;
        check_reply(
            || "X11 native bounds request failed.",
            self.0.xcb.configure_window(
                self.0.x_window,
                &xproto::ConfigureWindowAux::new()
                    .x(x)
                    .y(y)
                    .width(width as u32)
                    .height(height as u32),
            ),
        )?;
        self.0.xcb.flush()?;
        // Do not assign observed state here. The WM can refuse or alter this
        // request; only later ConfigureNotify describes the actual result.
        Ok(())
    }

    fn is_in_live_resize(&self) -> anyhow::Result<Option<bool>> {
        anyhow::ensure!(
            !self.0.state.borrow().destroyed,
            "native X11 window owner is closed"
        );
        // ConfigureNotify does not distinguish user and client geometry; EWMH
        // moveresize initiation does not report every WM-initiated transition.
        Ok(None)
    }

    fn set_resizable(&mut self, _enabled: bool) -> anyhow::Result<()> {
        anyhow::bail!(
            "X11 WM_NORMAL_HINTS are advisory; mandatory native resizability changes are unsupported"
        )
    }

    fn resizability(&self) -> anyhow::Result<Option<bool>> {
        Ok(None)
    }

    fn set_minimum_frame_size(
        &mut self,
        size: Size<Pixels>,
    ) -> anyhow::Result<crate::MinimumSizeSupport> {
        self.0.apply_minimum_frame(size)?;
        Ok(crate::MinimumSizeSupport::WindowManagerHint)
    }

    fn minimum_frame_size(&self) -> anyhow::Result<Option<crate::MinimumFrameSizeObservation>> {
        let state = self.0.state.borrow();
        anyhow::ensure!(
            !state.destroyed && !state.minimum_failed,
            "native X11 minimum owner is closed or invalid"
        );
        let scale = state.scale_factor;
        drop(state);
        let extents = self.0.minimum_frame_extents()?;
        let words = self.0.minimum_normal_hints()?;
        if words.is_empty() || words[0] & (1 << 4) == 0 {
            return Ok(None);
        }
        let size = crate::platform::window_minimum::frame_from_client(
            [words[5] as i32, words[6] as i32],
            scale,
            extents,
        )?;
        Ok(Some(crate::MinimumFrameSizeObservation {
            size,
            support: crate::MinimumSizeSupport::WindowManagerHint,
        }))
    }

    fn scale_factor(&self) -> f32 {
        self.0.state.borrow().scale_factor
    }

    fn appearance(&self) -> WindowAppearance {
        self.0.state.borrow().appearance
    }

    fn display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        Some(self.0.state.borrow().display.clone())
    }

    fn mouse_position(&self) -> Point<Pixels> {
        get_reply(
            || "X11 QueryPointer failed.",
            self.0.xcb.query_pointer(self.0.x_window),
        )
        .log_err()
        .map_or(Point::new(Pixels::ZERO, Pixels::ZERO), |reply| {
            Point::new((reply.root_x as u32).into(), (reply.root_y as u32).into())
        })
    }

    fn modifiers(&self) -> Modifiers {
        self.0
            .state
            .borrow()
            .client
            .0
            .upgrade()
            .map(|ref_cell| ref_cell.borrow().modifiers)
            .unwrap_or_default()
    }

    fn capslock(&self) -> crate::Capslock {
        self.0
            .state
            .borrow()
            .client
            .0
            .upgrade()
            .map(|ref_cell| ref_cell.borrow().capslock)
            .unwrap_or_default()
    }

    fn set_input_handler(&mut self, input_handler: PlatformInputHandler) {
        self.0.state.borrow_mut().input_handler = Some(input_handler);
    }

    fn take_input_handler(&mut self) -> Option<PlatformInputHandler> {
        self.0.state.borrow_mut().input_handler.take()
    }

    fn prompt(
        &self,
        _level: PromptLevel,
        _msg: &str,
        _detail: Option<&str>,
        _answers: &[PromptButton],
    ) -> Option<futures::channel::oneshot::Receiver<usize>> {
        None
    }

    fn activate(&self) {
        let data = [1, xproto::Time::CURRENT_TIME.into(), 0, 0, 0];
        let message = xproto::ClientMessageEvent::new(
            32,
            self.0.x_window,
            self.0.state.borrow().atoms._NET_ACTIVE_WINDOW,
            data,
        );
        self.0
            .xcb
            .send_event(
                false,
                self.0.state.borrow().x_root_window,
                xproto::EventMask::SUBSTRUCTURE_REDIRECT | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
                message,
            )
            .log_err();
        self.0
            .xcb
            .set_input_focus(
                xproto::InputFocus::POINTER_ROOT,
                self.0.x_window,
                xproto::Time::CURRENT_TIME,
            )
            .log_err();
        xcb_flush(&self.0.xcb);
    }

    fn is_active(&self) -> bool {
        self.0.state.borrow().active
    }

    fn is_hovered(&self) -> bool {
        self.0.state.borrow().hovered
    }

    fn set_title(&mut self, title: &str) {
        check_reply(
            || "X11 ChangeProperty8 on WM_NAME failed.",
            self.0.xcb.change_property8(
                xproto::PropMode::REPLACE,
                self.0.x_window,
                xproto::AtomEnum::WM_NAME,
                xproto::AtomEnum::STRING,
                title.as_bytes(),
            ),
        )
        .log_err();

        check_reply(
            || "X11 ChangeProperty8 on _NET_WM_NAME failed.",
            self.0.xcb.change_property8(
                xproto::PropMode::REPLACE,
                self.0.x_window,
                self.0.state.borrow().atoms._NET_WM_NAME,
                self.0.state.borrow().atoms.UTF8_STRING,
                title.as_bytes(),
            ),
        )
        .log_err();
        xcb_flush(&self.0.xcb);
    }

    fn set_app_id(&mut self, app_id: &str) {
        let mut data = Vec::with_capacity(app_id.len() * 2 + 1);
        data.extend(app_id.bytes()); // instance https://unix.stackexchange.com/a/494170
        data.push(b'\0');
        data.extend(app_id.bytes()); // class

        check_reply(
            || "X11 ChangeProperty8 for WM_CLASS failed.",
            self.0.xcb.change_property8(
                xproto::PropMode::REPLACE,
                self.0.x_window,
                xproto::AtomEnum::WM_CLASS,
                xproto::AtomEnum::STRING,
                &data,
            ),
        )
        .log_err();
    }

    fn map_window(&mut self) -> anyhow::Result<()> {
        check_reply(
            || "X11 MapWindow failed.",
            self.0.xcb.map_window(self.0.x_window),
        )?;
        Ok(())
    }

    fn set_background_appearance(&self, background_appearance: WindowBackgroundAppearance) {
        let mut state = self.0.state.borrow_mut();
        state.background_appearance = background_appearance;
        let transparent = state.is_transparent();
        let result = state.renderer.update_transparency(transparent);
        let executor = state.executor.clone();
        state.render_error.handle(result, &executor);
    }

    fn minimize(&self) {
        let state = self.0.state.borrow();
        const WINDOW_ICONIC_STATE: u32 = 3;
        let message = ClientMessageEvent::new(
            32,
            self.0.x_window,
            state.atoms.WM_CHANGE_STATE,
            [WINDOW_ICONIC_STATE, 0, 0, 0, 0],
        );
        check_reply(
            || "X11 SendEvent to minimize window failed.",
            self.0.xcb.send_event(
                false,
                state.x_root_window,
                xproto::EventMask::SUBSTRUCTURE_REDIRECT | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
                message,
            ),
        )
        .log_err();
    }

    fn zoom(&self) {
        let state = self.0.state.borrow();
        self.set_wm_hints(
            || "X11 SendEvent to maximize a window failed.",
            WmHintPropertyState::Toggle,
            state.atoms._NET_WM_STATE_MAXIMIZED_VERT,
            state.atoms._NET_WM_STATE_MAXIMIZED_HORZ,
        )
        .log_err();
    }

    fn toggle_fullscreen(&self) {
        let state = self.0.state.borrow();
        self.set_wm_hints(
            || "X11 SendEvent to fullscreen a window failed.",
            WmHintPropertyState::Toggle,
            state.atoms._NET_WM_STATE_FULLSCREEN,
            xproto::AtomEnum::NONE.into(),
        )
        .log_err();
    }

    fn is_fullscreen(&self) -> bool {
        self.0.state.borrow().fullscreen
    }

    fn on_request_frame(&self, callback: Box<dyn FnMut(RequestFrameOptions)>) {
        self.0.callbacks.borrow_mut().request_frame = Some(callback);
    }

    fn frame_waker(&self) -> Option<Rc<dyn Fn()>> {
        let state = Rc::downgrade(&self.0.state);
        let callbacks = Rc::downgrade(&self.0.callbacks);
        let executor = self.0.state.borrow().executor.clone();
        Some(demanded_frame::frame_waker(
            state,
            move |job| {
                executor.spawn(async move {
                    // The visible clock is removed for obscured/unmapped X11
                    // windows. Demand gets a paced one-shot, not an idle loop.
                    crate::Timer::after(std::time::Duration::from_millis(16)).await;
                    job();
                }).detach();
            },
            move |state| {
                let Some(callbacks) = callbacks.upgrade() else {
                    return demanded_frame::Delivery::Complete;
                };
                X11WindowStatePtr::request_frame(&state, &callbacks, RequestFrameOptions {
                    require_presentation: false,
                    force_render: false,
                })
            },
        ))
    }

    fn on_input(&self, callback: Box<dyn FnMut(PlatformInput) -> crate::DispatchEventResult>) {
        self.0.callbacks.borrow_mut().input = Some(callback);
    }

    fn on_active_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.0.callbacks.borrow_mut().active_status_change = Some(callback);
    }

    fn on_hover_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.0.callbacks.borrow_mut().hovered_status_change = Some(callback);
    }

    fn on_resize(&self, callback: Box<dyn FnMut(Size<Pixels>, f32)>) {
        self.0.callbacks.borrow_mut().resize = Some(callback);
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
        let mut inner = self.0.state.borrow_mut();
        let result = inner.renderer.draw(scene);
        let executor = inner.executor.clone();
        if inner.render_error.handle(result, &executor) {
            inner.render_error.clear();
        }
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        let inner = self.0.state.borrow();
        inner.renderer.sprite_atlas().clone()
    }

    fn show_window_menu(&self, position: Point<Pixels>) {
        let state = self.0.state.borrow();

        check_reply(
            || "X11 UngrabPointer failed.",
            self.0.xcb.ungrab_pointer(x11rb::CURRENT_TIME),
        )
        .log_err();

        let Some(coords) = self.get_root_position(position).log_err() else {
            return;
        };
        let message = ClientMessageEvent::new(
            32,
            self.0.x_window,
            state.atoms._GTK_SHOW_WINDOW_MENU,
            [
                XINPUT_ALL_DEVICE_GROUPS as u32,
                coords.dst_x as u32,
                coords.dst_y as u32,
                0,
                0,
            ],
        );
        check_reply(
            || "X11 SendEvent to show window menu failed.",
            self.0.xcb.send_event(
                false,
                state.x_root_window,
                xproto::EventMask::SUBSTRUCTURE_REDIRECT | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
                message,
            ),
        )
        .log_err();
    }

    fn start_window_move(&self) {
        const MOVERESIZE_MOVE: u32 = 8;
        self.send_moveresize(MOVERESIZE_MOVE).log_err();
    }

    fn start_window_resize(&self, edge: ResizeEdge) {
        self.send_moveresize(edge.to_moveresize()).log_err();
    }

    fn window_decorations(&self) -> crate::Decorations {
        let state = self.0.state.borrow();

        // Client window decorations require compositor support
        if !state.client_side_decorations_supported {
            return Decorations::Server;
        }

        match state.decorations {
            WindowDecorations::Server => Decorations::Server,
            WindowDecorations::Client => {
                let tiling = if state.fullscreen {
                    Tiling::tiled()
                } else if let Some(edge_constraints) = &state.edge_constraints {
                    edge_constraints.to_tiling()
                } else {
                    // https://source.chromium.org/chromium/chromium/src/+/main:ui/ozone/platform/x11/x11_window.cc;l=2519;drc=1f14cc876cc5bf899d13284a12c451498219bb2d
                    Tiling {
                        top: state.maximized_vertical,
                        bottom: state.maximized_vertical,
                        left: state.maximized_horizontal,
                        right: state.maximized_horizontal,
                    }
                };
                Decorations::Client { tiling }
            }
        }
    }

    fn set_client_inset(&self, inset: Pixels) {
        let mut state = self.0.state.borrow_mut();

        let dp = (inset.0 * state.scale_factor) as u32;

        let insets = if state.fullscreen {
            [0, 0, 0, 0]
        } else if let Some(edge_constraints) = &state.edge_constraints {
            let left = if edge_constraints.left_tiled { 0 } else { dp };
            let top = if edge_constraints.top_tiled { 0 } else { dp };
            let right = if edge_constraints.right_tiled { 0 } else { dp };
            let bottom = if edge_constraints.bottom_tiled { 0 } else { dp };

            [left, right, top, bottom]
        } else {
            let (left, right) = if state.maximized_horizontal {
                (0, 0)
            } else {
                (dp, dp)
            };
            let (top, bottom) = if state.maximized_vertical {
                (0, 0)
            } else {
                (dp, dp)
            };
            [left, right, top, bottom]
        };

        if state.last_insets != insets {
            state.last_insets = insets;

            check_reply(
                || "X11 ChangeProperty for _GTK_FRAME_EXTENTS failed.",
                self.0.xcb.change_property(
                    xproto::PropMode::REPLACE,
                    self.0.x_window,
                    state.atoms._GTK_FRAME_EXTENTS,
                    xproto::AtomEnum::CARDINAL,
                    size_of::<u32>() as u8 * 8,
                    4,
                    bytemuck::cast_slice::<u32, u8>(&insets),
                ),
            )
            .log_err();
        }
    }

    fn request_decorations(&self, mut decorations: crate::WindowDecorations) {
        let mut state = self.0.state.borrow_mut();

        if matches!(decorations, crate::WindowDecorations::Client)
            && !state.client_side_decorations_supported
        {
            log::info!(
                "x11: no compositor present, falling back to server-side window decorations"
            );
            decorations = crate::WindowDecorations::Server;
        }

        // https://github.com/rust-windowing/winit/blob/master/src/platform_impl/linux/x11/util/hint.rs#L53-L87
        let hints_data: [u32; 5] = match decorations {
            WindowDecorations::Server => [1 << 1, 0, 1, 0, 0],
            WindowDecorations::Client => [1 << 1, 0, 0, 0, 0],
        };

        let success = check_reply(
            || "X11 ChangeProperty for _MOTIF_WM_HINTS failed.",
            self.0.xcb.change_property(
                xproto::PropMode::REPLACE,
                self.0.x_window,
                state.atoms._MOTIF_WM_HINTS,
                state.atoms._MOTIF_WM_HINTS,
                size_of::<u32>() as u8 * 8,
                5,
                bytemuck::cast_slice::<u32, u8>(&hints_data),
            ),
        )
        .log_err();

        let Some(()) = success else {
            return;
        };

        match decorations {
            WindowDecorations::Server => {
                state.decorations = WindowDecorations::Server;
                let is_transparent = state.is_transparent();
                let result = state.renderer.update_transparency(is_transparent);
                let executor = state.executor.clone();
                state.render_error.handle(result, &executor);
            }
            WindowDecorations::Client => {
                state.decorations = WindowDecorations::Client;
                let is_transparent = state.is_transparent();
                let result = state.renderer.update_transparency(is_transparent);
                let executor = state.executor.clone();
                state.render_error.handle(result, &executor);
            }
        }

        drop(state);
        let mut callbacks = self.0.callbacks.borrow_mut();
        if let Some(appearance_changed) = callbacks.appearance_changed.as_mut() {
            appearance_changed();
        }
    }

    fn update_ime_position(&self, bounds: Bounds<Pixels>) {
        let mut state = self.0.state.borrow_mut();
        let client = state.client.clone();
        drop(state);
        client.update_ime_position(bounds);
    }

    fn gpu_specs(&self) -> Option<GpuSpecs> {
        self.0.state.borrow().renderer.gpu_specs().into()
    }
}

#[cfg(test)]
mod x11_frame_placement_tests {
    use super::*;
    use crate::point;

    fn observe_north_west_request(
        request: [i32; 4],
        scale: f32,
        extents: [u32; 4],
    ) -> Bounds<Pixels> {
        let [x, y, width, height] = request;
        let client = Bounds::new(
            point(
                px((x + extents[0] as i32) as f32 / scale),
                px((y + extents[2] as i32) as f32 / scale),
            ),
            size(px(width as f32 / scale), px(height as f32 / scale)),
        );
        outer_frame_bounds(client, scale, extents)
    }

    #[test]
    fn repeated_server_decorated_placement_preserves_native_frame() {
        let extents = [1, 1, 20, 5];
        for scale in [1., 1.5, 2.] {
            for origin in [point(px(28.), px(198.)), point(px(-976.), px(-16.))] {
                let mut observed_origin = origin;
                for height in [64., 700., 64., 1200., 64., 700., 64.] {
                    let requested = Bounds::new(observed_origin, size(px(400.), px(height)));
                    let native =
                        crate::platform::window_placement::device_rect(requested, scale).unwrap();
                    let configure =
                        configure_frame_bounds(native, extents, xproto::Gravity::NORTH_WEST)
                            .unwrap();
                    assert_eq!(configure[0..2], native[0..2]);
                    assert_eq!(configure[2], native[2] - 2);
                    assert_eq!(configure[3], native[3] - 25);
                    let observed = observe_north_west_request(configure, scale, extents);
                    assert_eq!(observed, requested);
                    assert_eq!(observed.origin, origin);
                    observed_origin = observed.origin;
                }
            }
        }
    }

    #[test]
    fn fitted_tall_frame_includes_native_borders_not_only_the_viewport() {
        let area = Bounds::new(point(px(-1920.), px(-200.)), size(px(1920.), px(1080.)));
        let extents = [1, 1, 20, 5];
        let native = crate::platform::window_placement::device_rect(area, 1.).unwrap();
        let configure =
            configure_frame_bounds(native, extents, xproto::Gravity::NORTH_WEST).unwrap();
        assert_eq!(configure, [-1920, -200, 1918, 1055]);
        assert_eq!(observe_north_west_request(configure, 1., extents), area);
    }

    #[test]
    fn client_decorations_and_static_gravity_keep_client_coordinates() {
        let native = [-1500, -200, 400, 700];
        assert_eq!(
            configure_frame_bounds(native, [0; 4], xproto::Gravity::NORTH_WEST).unwrap(),
            native
        );
        assert_eq!(
            configure_frame_bounds(native, [1, 1, 20, 5], xproto::Gravity::STATIC).unwrap(),
            [-1499, -180, 398, 675]
        );
        assert!(
            configure_frame_bounds([0, 0, 400, 25], [1, 1, 20, 5], xproto::Gravity::NORTH_WEST)
                .is_err()
        );
    }
}
