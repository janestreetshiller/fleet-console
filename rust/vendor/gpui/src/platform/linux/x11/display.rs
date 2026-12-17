use crate::{Bounds, DisplayId, Pixels, PlatformDisplay, Point, Size, px};
use anyhow::{Context as _, ensure};
use std::{ffi::CStr, sync::Arc};
use uuid::Uuid;
use x11rb::{
    connection::Connection as _,
    protocol::randr::ConnectionExt as _,
    protocol::xproto::{AtomEnum, ConnectionExt as _, Window},
    xcb_ffi::XCBConnection,
};

#[derive(Debug)]
struct WorkAreaQuery {
    connection: Arc<XCBConnection>,
    root: Window,
}
impl WorkAreaQuery {
    fn new(
        live: &XCBConnection,
        screen: usize,
        live_primary: usize,
        display_name: Option<&CStr>,
    ) -> anyhow::Result<Self> {
        let display_name =
            display_name.context("DISPLAY was unavailable when the live X11 backend connected")?;
        let (connection, selected) = XCBConnection::connect(Some(display_name))?;
        let expected = live
            .setup()
            .roots
            .get(screen)
            .context("live X11 work-area screen missing")?;
        let actual = connection
            .setup()
            .roots
            .get(screen)
            .context("query X11 work-area screen missing")?;
        ensure!(
            selected == live_primary
                && connection.setup().vendor == live.setup().vendor
                && connection.setup().release_number == live.setup().release_number
                && connection.setup().roots.len() == live.setup().roots.len()
                && actual.root == expected.root
                && actual.root_visual == expected.root_visual
                && actual.root_depth == expected.root_depth,
            "read-only X11 work-area connection differs from live server/screen setup"
        );
        Ok(Self {
            root: actual.root,
            connection: Arc::new(connection),
        })
    }
    /// Only fixed-size native properties are requested. This connection owns no
    /// event/input selection and never shares the renderer's Rc connection.
    fn property(
        &self,
        window: Window,
        name: &[u8],
        expected: AtomEnum,
        offset: u32,
        count: u32,
        allow_remainder: bool,
    ) -> anyhow::Result<Option<Vec<u32>>> {
        let atom = self.connection.intern_atom(true, name)?.reply()?.atom;
        if atom == u32::from(AtomEnum::NONE) {
            return Ok(None);
        }
        let reply = self
            .connection
            .get_property(false, window, atom, expected, offset, count)?
            .reply()?;
        if reply.type_ == u32::from(AtomEnum::NONE) {
            return Ok(None);
        }
        ensure!(
            reply.type_ == u32::from(expected) && reply.format == 32,
            "X11 work-area property has unexpected native type/format"
        );
        ensure!(
            reply.value.len() == count as usize * 4 && (allow_remainder || reply.bytes_after == 0),
            "X11 work-area property has an incomplete or excessive payload"
        );
        let value = reply
            .value32()
            .context("X11 work-area property is not CARDINAL/32")?
            .collect::<Vec<_>>();
        ensure!(
            value.len() == count as usize,
            "X11 work-area property cardinal count differs"
        );
        Ok(Some(value))
    }
    fn rectangle(&self) -> anyhow::Result<Option<[f64; 4]>> {
        // Both supporting-check values must identify the same existing WM
        // child; a stale root property alone cannot certify a usable work area.
        let Some(wm) = self.property(
            self.root,
            b"_NET_SUPPORTING_WM_CHECK",
            AtomEnum::WINDOW,
            0,
            1,
            false,
        )?
        else {
            return Ok(None);
        };
        let Some(child) = self.property(
            wm[0],
            b"_NET_SUPPORTING_WM_CHECK",
            AtomEnum::WINDOW,
            0,
            1,
            false,
        )?
        else {
            return Ok(None);
        };
        ensure!(
            wm == child && wm[0] != 0,
            "X11 supporting WM checks disagree"
        );
        let Some(desktop) = self.property(
            self.root,
            b"_NET_CURRENT_DESKTOP",
            AtomEnum::CARDINAL,
            0,
            1,
            false,
        )?
        else {
            return Ok(None);
        };
        let offset = desktop[0]
            .checked_mul(4)
            .context("X11 current desktop work-area offset overflow")?;
        let Some(area) = self.property(
            self.root,
            b"_NET_WORKAREA",
            AtomEnum::CARDINAL,
            offset,
            4,
            true,
        )?
        else {
            return Ok(None);
        };
        Ok(Some([
            f64::from(area[0]),
            f64::from(area[1]),
            f64::from(area[2]),
            f64::from(area[3]),
        ]))
    }
}

#[derive(Debug)]
pub(crate) struct X11Display {
    x_screen_index: usize,
    bounds: Bounds<Pixels>,
    scale_factor: f32,
    query: Result<WorkAreaQuery, String>,
    uuid: Uuid,
}
impl X11Display {
    pub(crate) fn new(
        xcb: &XCBConnection,
        scale_factor: f32,
        x_screen_index: usize,
        live_primary: usize,
        display_name: Option<&CStr>,
    ) -> anyhow::Result<Self> {
        let screen = xcb
            .setup()
            .roots
            .get(x_screen_index)
            .with_context(|| format!("No screen found with index {x_screen_index}"))?;
        ensure!(
            scale_factor.is_finite() && scale_factor > 0.,
            "invalid X11 display scale"
        );
        let query = WorkAreaQuery::new(xcb, x_screen_index, live_primary, display_name)
            .map_err(|error| error.to_string());
        Ok(Self {
            x_screen_index,
            bounds: Bounds {
                origin: Default::default(),
                size: Size {
                    width: px(screen.width_in_pixels as f32 / scale_factor),
                    height: px(screen.height_in_pixels as f32 / scale_factor),
                },
            },
            scale_factor,
            query,
            uuid: Uuid::from_bytes([0; 16]),
        })
    }

    fn work_area(&self, position: Option<Point<Pixels>>) -> anyhow::Result<Option<Bounds<Pixels>>> {
        let query = self.query.as_ref().map_err(|error| anyhow::anyhow!("{error}"))?;
        let Some(area) = query.rectangle()? else {
            return Ok(None);
        };
        let geometry = query.connection.get_geometry(query.root)?.reply()?;
        let scale = f64::from(self.scale_factor);
        let logical_area = super::super::super::usable_bounds::top_left_work_area(
            [0., 0., f64::from(geometry.width), f64::from(geometry.height)],
            area,
            scale,
        )?;
        let Some(position) = position else { return Ok(Some(logical_area)) };
        // RandR 1.5 describes actual monitors even when EWMH advertises
        // a single rectangle for the virtual desktop.
        let Some(monitors) = query.connection.randr_get_monitors(query.root, true)
            .ok().and_then(|request| request.reply().ok())
        else { return Ok(Some(logical_area)) };
        let x = f64::from(position.x) * scale;
        let y = f64::from(position.y) * scale;
        let distance = |[left, top, width, height]: [f64; 4]| {
            let dx = x - x.clamp(left, left + width);
            let dy = y - y.clamp(top, top + height);
            dx * dx + dy * dy
        };
        let Some(monitor) = monitors.monitors.iter().filter(|m| m.width > 0 && m.height > 0)
            .map(|m| [f64::from(m.x), f64::from(m.y), f64::from(m.width), f64::from(m.height)])
            .min_by(|a, b| distance(*a).total_cmp(&distance(*b)))
        else { return Ok(Some(logical_area)) };
        let left = area[0].max(monitor[0]);
        let top = area[1].max(monitor[1]);
        let right = (area[0] + area[2]).min(monitor[0] + monitor[2]);
        let bottom = (area[1] + area[3]).min(monitor[1] + monitor[3]);
        super::super::super::usable_bounds::top_left_work_area(
            monitor, [left, top, right - left, bottom - top], scale,
        ).map(Some)
    }
}
impl PlatformDisplay for X11Display {
    fn id(&self) -> DisplayId {
        DisplayId(self.x_screen_index as u32)
    }
    fn uuid(&self) -> anyhow::Result<Uuid> {
        Ok(self.uuid)
    }
    fn bounds(&self) -> Bounds<Pixels> {
        self.bounds
    }
    fn usable_bounds(&self) -> anyhow::Result<Option<Bounds<Pixels>>> {
        self.work_area(None)
    }

    fn usable_bounds_near(&self, position: Point<Pixels>) -> anyhow::Result<Option<Bounds<Pixels>>> {
        self.work_area(Some(position))
    }
}
