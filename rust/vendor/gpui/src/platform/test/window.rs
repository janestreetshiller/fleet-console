use crate::{
    AnyWindowHandle, AtlasKey, AtlasTextureId, AtlasTile, Bounds, DispatchEventResult, GpuSpecs,
    Pixels, Platform, PlatformAtlas, PlatformDisplay, PlatformInput, PlatformInputHandler,
    PlatformWindow, Point, PromptButton, RequestFrameOptions, Size, TestPlatform, TileId,
    WindowAppearance, WindowBackgroundAppearance, WindowBounds, WindowControlArea,
    WindowGeometryInteraction, WindowParams,
};
use collections::HashMap;
use parking_lot::Mutex;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use std::{
    rc::{Rc, Weak},
    sync::{self, Arc},
};

type InputContextReset = Box<
    dyn FnMut(
        crate::EntityId,
    ) -> anyhow::Result<futures::channel::oneshot::Receiver<Result<(), String>>>,
>;

pub(crate) struct TestWindowState {
    pub(crate) bounds: Bounds<Pixels>,
    pub(crate) handle: AnyWindowHandle,
    display: Rc<dyn PlatformDisplay>,
    pub(crate) title: Option<String>,
    pub(crate) edited: bool,
    platform: Weak<TestPlatform>,
    sprite_atlas: Arc<dyn PlatformAtlas>,
    pub(crate) should_close_handler: Option<Box<dyn FnMut() -> bool>>,
    hit_test_window_control_callback: Option<Box<dyn FnMut() -> Option<WindowControlArea>>>,
    input_callback: Option<Box<dyn FnMut(PlatformInput) -> DispatchEventResult>>,
    active_status_change_callback: Option<Box<dyn FnMut(bool)>>,
    hover_status_change_callback: Option<Box<dyn FnMut(bool)>>,
    resize_callback: Option<Box<dyn FnMut(Size<Pixels>, f32)>>,
    geometry_interaction_callback: Option<Box<dyn FnMut(WindowGeometryInteraction)>>,
    geometry: crate::platform::window_placement::NativeGeometry,
    placement: crate::platform::window_placement::DeferredPlacement,
    resizable: bool,
    minimum_change: crate::platform::window_placement::DeferredPlacement,
    minimum_frame: Option<Size<Pixels>>,
    pub(crate) minimum_content: Option<Size<Pixels>>,
    pub(crate) minimum_border: [i32; 2],
    pub(crate) minimum_support: Option<crate::MinimumSizeSupport>,
    moved_callback: Option<Box<dyn FnMut()>>,
    input_handler: Option<PlatformInputHandler>,
    pub(crate) input_context_reset: Option<InputContextReset>,
    is_fullscreen: bool,
}

pub(crate) struct TestWindow(pub(crate) Rc<Mutex<TestWindowState>>, bool);

impl Clone for TestWindow {
    fn clone(&self) -> Self {
        Self(self.0.clone(), false)
    }
}
impl Drop for TestWindow {
    fn drop(&mut self) {
        // Only the platform-owned wrapper closes minimum custody. Test handles
        // and the active-window registry are non-owning clones of this token.
        if self.1 {
            self.0.lock().minimum_change.close();
        }
    }
}

impl HasWindowHandle for TestWindow {
    fn window_handle(
        &self,
    ) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
        unimplemented!("Test Windows are not backed by a real platform window")
    }
}

impl HasDisplayHandle for TestWindow {
    fn display_handle(
        &self,
    ) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        unimplemented!("Test Windows are not backed by a real platform window")
    }
}

impl TestWindow {
    pub fn new(
        handle: AnyWindowHandle,
        params: WindowParams,
        platform: Weak<TestPlatform>,
        display: Rc<dyn PlatformDisplay>,
    ) -> Self {
        Self(
            Rc::new(Mutex::new(TestWindowState {
                bounds: params.bounds,
                display,
                platform,
                handle,
                sprite_atlas: Arc::new(TestAtlas::new()),
                title: Default::default(),
                edited: false,
                should_close_handler: None,
                hit_test_window_control_callback: None,
                input_callback: None,
                active_status_change_callback: None,
                hover_status_change_callback: None,
                resize_callback: None,
                geometry_interaction_callback: None,
                geometry: Default::default(),
                placement: Default::default(),
                resizable: params.is_resizable,
                minimum_change: Default::default(),
                minimum_frame: None,
                minimum_content: params.window_min_size,
                minimum_border: [0, 0],
                minimum_support: Some(crate::MinimumSizeSupport::NativeTracking),
                moved_callback: None,
                input_handler: None,
                input_context_reset: None,
                is_fullscreen: false,
            })),
            true,
        )
    }

    pub fn simulate_resize(&mut self, size: Size<Pixels>) {
        let scale_factor = self.scale_factor();
        let mut lock = self.0.lock();
        lock.bounds.size = size;
        let Some(mut callback) = lock.resize_callback.take() else {
            return;
        };
        drop(lock);
        callback(size, scale_factor);
        self.0.lock().resize_callback = Some(callback);
    }

    pub(crate) fn simulate_geometry_interaction(&mut self, interaction: WindowGeometryInteraction) {
        let (event, callback) = {
            let mut state = self.0.lock();
            let event = match interaction {
                WindowGeometryInteraction::Began { resizing } => {
                    state.geometry.classify_command(resizing);
                    let event = state.geometry.begin();
                    if event.is_some() {
                        state.placement.invalidate().unwrap();
                        state.minimum_change.invalidate().unwrap();
                    }
                    event
                }
                WindowGeometryInteraction::Ended => state.geometry.end(),
            };
            let callback = state.geometry_interaction_callback.take();
            (event, callback)
        };
        if let Some(mut callback) = callback {
            if let Some(event) = event {
                callback(event);
            }
            let mut state = self.0.lock();
            if state.geometry_interaction_callback.is_none() {
                state.geometry_interaction_callback = Some(callback);
            }
        }
    }

    pub(crate) fn simulate_active_status_change(&self, active: bool) {
        let mut lock = self.0.lock();
        let Some(mut callback) = lock.active_status_change_callback.take() else {
            return;
        };
        drop(lock);
        callback(active);
        self.0.lock().active_status_change_callback = Some(callback);
    }

    pub fn simulate_input(&mut self, event: PlatformInput) -> bool {
        let mut lock = self.0.lock();
        let Some(mut callback) = lock.input_callback.take() else {
            return false;
        };
        drop(lock);
        let result = callback(event);
        self.0.lock().input_callback = Some(callback);
        !result.propagate
    }
}

impl PlatformWindow for TestWindow {
    fn bounds(&self) -> Bounds<Pixels> {
        self.0.lock().bounds
    }

    fn window_bounds(&self) -> WindowBounds {
        WindowBounds::Windowed(self.bounds())
    }

    fn is_maximized(&self) -> bool {
        false
    }

    fn content_size(&self) -> Size<Pixels> {
        self.bounds().size
    }

    fn resize(&mut self, size: Size<Pixels>) {
        let mut lock = self.0.lock();
        if lock.geometry.active() {
            return;
        }
        lock.bounds.size = size;
    }

    fn request_bounds(&mut self, bounds: Bounds<Pixels>) -> anyhow::Result<()> {
        crate::platform::window_placement::validate_request(bounds)?;
        let mut state = self.0.lock();
        anyhow::ensure!(
            !state.geometry.active(),
            "fixture native geometry owns placement"
        );
        let generation = state.placement.queue()?;
        let executor = state
            .platform
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("fixture platform is closed"))?
            .foreground_executor();
        drop(state);
        let owner = Rc::downgrade(&self.0);
        executor
            .spawn(async move {
                let Some(owner) = owner.upgrade() else { return };
                let (mut moved, mut resized) = {
                    let mut state = owner.lock();
                    if !state.placement.is_current(generation) || state.geometry.active() {
                        return;
                    }
                    state.bounds = bounds;
                    (state.moved_callback.take(), state.resize_callback.take())
                };
                if let Some(callback) = &mut moved {
                    callback();
                }
                if let Some(callback) = &mut resized {
                    callback(bounds.size, 2.0);
                }
                let mut state = owner.lock();
                if state.moved_callback.is_none() {
                    state.moved_callback = moved;
                }
                if state.resize_callback.is_none() {
                    state.resize_callback = resized;
                }
            })
            .detach();
        Ok(())
    }

    fn is_in_live_resize(&self) -> anyhow::Result<Option<bool>> {
        Ok(self.0.lock().geometry.live_resize())
    }

    fn set_resizable(&mut self, enabled: bool) -> anyhow::Result<()> {
        let mut state = self.0.lock();
        anyhow::ensure!(
            !state.geometry.active(),
            "fixture native geometry owns style"
        );
        state.resizable = enabled;
        Ok(())
    }

    fn resizability(&self) -> anyhow::Result<Option<bool>> {
        Ok(Some(self.0.lock().resizable))
    }

    fn set_minimum_frame_size(
        &mut self,
        size: Size<Pixels>,
    ) -> anyhow::Result<crate::MinimumSizeSupport> {
        crate::platform::window_minimum::device_minimum(size, self.scale_factor())?;
        let mut state = self.0.lock();
        let support = state
            .minimum_support
            .ok_or_else(|| anyhow::anyhow!("fixture native frame minimum is unsupported"))?;
        anyhow::ensure!(
            !state.geometry.active() && !state.is_fullscreen,
            "fixture native geometry owns minimum policy"
        );
        let generation = state.minimum_change.queue()?;
        let executor = state
            .platform
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("fixture platform is closed"))?
            .foreground_executor();
        drop(state);
        let owner = Rc::downgrade(&self.0);
        executor
            .spawn(async move {
                let Some(owner) = owner.upgrade() else { return };
                let mut state = owner.lock();
                if state.minimum_change.is_current(generation)
                    && !state.geometry.active()
                    && !state.is_fullscreen
                {
                    state.minimum_frame = Some(size);
                }
            })
            .detach();
        Ok(support)
    }

    fn minimum_frame_size(&self) -> anyhow::Result<Option<crate::MinimumFrameSizeObservation>> {
        let state = self.0.lock();
        anyhow::ensure!(
            state.minimum_change.is_open(),
            "fixture native minimum owner is closed"
        );
        let Some(support) = state.minimum_support else {
            return Ok(None);
        };
        // Explicit fixture state stands in for a native tracking handler. This
        // getter does not establish any real operating-system capability.
        let minimum = crate::platform::window_minimum::windows_tracking(
            state.minimum_frame,
            state.minimum_content,
            2.,
            state.minimum_border,
        )?;
        Ok(minimum.map(|minimum| crate::MinimumFrameSizeObservation {
            size: crate::size(
                crate::px(minimum[0] as f32 / 2.),
                crate::px(minimum[1] as f32 / 2.),
            ),
            support,
        }))
    }

    fn scale_factor(&self) -> f32 {
        2.0
    }

    fn appearance(&self) -> WindowAppearance {
        WindowAppearance::Light
    }

    fn display(&self) -> Option<std::rc::Rc<dyn crate::PlatformDisplay>> {
        Some(self.0.lock().display.clone())
    }

    fn mouse_position(&self) -> Point<Pixels> {
        Point::default()
    }

    fn modifiers(&self) -> crate::Modifiers {
        crate::Modifiers::default()
    }

    fn capslock(&self) -> crate::Capslock {
        crate::Capslock::default()
    }

    fn set_input_handler(&mut self, input_handler: PlatformInputHandler) {
        self.0.lock().input_handler = Some(input_handler);
    }

    fn take_input_handler(&mut self) -> Option<PlatformInputHandler> {
        self.0.lock().input_handler.take()
    }

    fn reset_input_context(
        &mut self,
        owner: crate::EntityId,
    ) -> anyhow::Result<futures::channel::oneshot::Receiver<Result<(), String>>> {
        let mut callback = self
            .0
            .lock()
            .input_context_reset
            .take()
            .ok_or_else(|| anyhow::anyhow!("test native reset was not configured"))?;
        let result = callback(owner);
        self.0.lock().input_context_reset = Some(callback);
        result
    }

    fn prompt(
        &self,
        _level: crate::PromptLevel,
        msg: &str,
        detail: Option<&str>,
        answers: &[PromptButton],
    ) -> Option<futures::channel::oneshot::Receiver<usize>> {
        Some(
            self.0
                .lock()
                .platform
                .upgrade()
                .expect("platform dropped")
                .prompt(msg, detail, answers),
        )
    }

    fn activate(&self) {
        self.0
            .lock()
            .platform
            .upgrade()
            .unwrap()
            .set_active_window(Some(self.clone()))
    }

    fn is_active(&self) -> bool {
        false
    }

    fn is_hovered(&self) -> bool {
        false
    }

    fn set_title(&mut self, title: &str) {
        self.0.lock().title = Some(title.to_owned());
    }

    fn set_app_id(&mut self, _app_id: &str) {}

    fn set_background_appearance(&self, _background: WindowBackgroundAppearance) {}

    fn set_edited(&mut self, edited: bool) {
        self.0.lock().edited = edited;
    }

    fn show_character_palette(&self) {
        unimplemented!()
    }

    fn minimize(&self) {
        unimplemented!()
    }

    fn zoom(&self) {
        unimplemented!()
    }

    fn toggle_fullscreen(&self) {
        let mut lock = self.0.lock();
        lock.is_fullscreen = !lock.is_fullscreen;
    }

    fn is_fullscreen(&self) -> bool {
        self.0.lock().is_fullscreen
    }

    fn on_request_frame(&self, _callback: Box<dyn FnMut(RequestFrameOptions)>) {}

    fn on_input(&self, callback: Box<dyn FnMut(crate::PlatformInput) -> DispatchEventResult>) {
        self.0.lock().input_callback = Some(callback)
    }

    fn on_active_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.0.lock().active_status_change_callback = Some(callback)
    }

    fn on_hover_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.0.lock().hover_status_change_callback = Some(callback)
    }

    fn on_resize(&self, callback: Box<dyn FnMut(Size<Pixels>, f32)>) {
        self.0.lock().resize_callback = Some(callback)
    }

    fn on_geometry_interaction(
        &self,
        callback: Box<dyn FnMut(WindowGeometryInteraction)>,
    ) -> anyhow::Result<()> {
        self.0.lock().geometry_interaction_callback = Some(callback);
        Ok(())
    }

    fn on_moved(&self, callback: Box<dyn FnMut()>) {
        self.0.lock().moved_callback = Some(callback)
    }

    fn on_should_close(&self, callback: Box<dyn FnMut() -> bool>) {
        self.0.lock().should_close_handler = Some(callback);
    }

    fn on_close(&self, _callback: Box<dyn FnOnce()>) {}

    fn on_hit_test_window_control(&self, callback: Box<dyn FnMut() -> Option<WindowControlArea>>) {
        self.0.lock().hit_test_window_control_callback = Some(callback);
    }

    fn on_appearance_changed(&self, _callback: Box<dyn FnMut()>) {}

    fn draw(&self, _scene: &crate::Scene) {}

    fn sprite_atlas(&self) -> sync::Arc<dyn crate::PlatformAtlas> {
        self.0.lock().sprite_atlas.clone()
    }

    fn as_test(&mut self) -> Option<&mut TestWindow> {
        Some(self)
    }

    #[cfg(target_os = "windows")]
    fn get_raw_handle(&self) -> windows::Win32::Foundation::HWND {
        unimplemented!()
    }

    fn show_window_menu(&self, _position: Point<Pixels>) {
        unimplemented!()
    }

    fn start_window_move(&self) {
        unimplemented!()
    }

    fn update_ime_position(&self, _bounds: Bounds<Pixels>) {}

    fn gpu_specs(&self) -> Option<GpuSpecs> {
        None
    }
}

pub(crate) struct TestAtlasState {
    next_id: u32,
    tiles: HashMap<AtlasKey, AtlasTile>,
}

pub(crate) struct TestAtlas(Mutex<TestAtlasState>);

impl TestAtlas {
    pub fn new() -> Self {
        TestAtlas(Mutex::new(TestAtlasState {
            next_id: 0,
            tiles: HashMap::default(),
        }))
    }
}

impl PlatformAtlas for TestAtlas {
    fn get_or_insert_with<'a>(
        &self,
        key: &crate::AtlasKey,
        build: &mut dyn FnMut() -> anyhow::Result<
            Option<(Size<crate::DevicePixels>, std::borrow::Cow<'a, [u8]>)>,
        >,
    ) -> anyhow::Result<Option<crate::AtlasTile>> {
        let mut state = self.0.lock();
        if let Some(tile) = state.tiles.get(key) {
            return Ok(Some(tile.clone()));
        }
        drop(state);

        let Some((size, _)) = build()? else {
            return Ok(None);
        };

        let mut state = self.0.lock();
        state.next_id += 1;
        let texture_id = state.next_id;
        state.next_id += 1;
        let tile_id = state.next_id;

        state.tiles.insert(
            key.clone(),
            crate::AtlasTile {
                texture_id: AtlasTextureId {
                    index: texture_id,
                    kind: crate::AtlasTextureKind::Monochrome,
                },
                tile_id: TileId(tile_id),
                padding: 0,
                bounds: crate::Bounds {
                    origin: Point::default(),
                    size,
                },
            },
        );

        Ok(Some(state.tiles[key].clone()))
    }

    fn remove(&self, key: &AtlasKey) {
        let mut state = self.0.lock();
        state.tiles.remove(key);
    }
}
