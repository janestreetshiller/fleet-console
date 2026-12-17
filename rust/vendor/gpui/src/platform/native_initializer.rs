use crate::WindowId;
use anyhow::Result;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use std::{fmt::Debug, marker::PhantomData, rc::Rc, sync::Arc};

/// Attaches a native integration before GPUI first exposes or focuses a window.
///
/// Callbacks run on the native owner thread, with live process-owned handles.
/// They must not reenter App/Window, run the event loop or retain handles beyond
/// their window's lifetime. Store non-Send adapters on that owner thread, rather
/// than inside the Send + Sync callback. A requested initializer is refused by
/// test/headless backends that have no native handles.
pub trait NativeWindowInitializer: Debug + Send + Sync + 'static {
    /// Called once after native setup, before the initial responder/show/map/commit.
    ///
    /// # Safety
    /// Handles must designate the live process-owned native host on its owning
    /// thread, before initial responder/show/map/commit. Do not manufacture raw
    /// handles or attach another adapter to an already adapted host.
    unsafe fn initialize(
        &self,
        window_id: WindowId,
        window: RawWindowHandle,
        display: RawDisplayHandle,
    ) -> Result<()>;

    /// Idempotently release an attachment after failed construction, on the same
    /// thread while its native handles are still live. Do not panic or reenter GPUI.
    fn rollback(&self, window_id: WindowId);

    /// Release successful attachments before native teardown as well. Do not
    /// reenter GPUI or panic. The default cleanup delegates to idempotent rollback.
    fn before_destroy(&self, window_id: WindowId) {
        self.rollback(window_id);
    }
}

/// Retained on the owner-thread wrapper, outside shared native state mutexes.
/// Invoke at the beginning of native Drop, including root-construction unwinds.
pub(crate) struct NativeWindowCleanup {
    initializer: Option<Arc<dyn NativeWindowInitializer>>,
    window_id: WindowId,
    _owner_thread: PhantomData<Rc<()>>,
}
impl NativeWindowCleanup {
    pub(crate) fn new(
        window_id: WindowId,
        initializer: Option<Arc<dyn NativeWindowInitializer>>,
    ) -> Self {
        Self {
            initializer,
            window_id,
            _owner_thread: PhantomData,
        }
    }
    pub(crate) fn before_destroy(&self) {
        if let Some(initializer) = &self.initializer {
            initializer.before_destroy(self.window_id);
        }
    }
}

/// Constructor-local guard: it stores only the callback, never a native adapter.
/// Declare it after the owned native window so rollback precedes native Drop.
pub(crate) struct NativeWindowInitializerGuard {
    initializer: Option<Arc<dyn NativeWindowInitializer>>,
    window_id: WindowId,
    armed: bool,
    _owner_thread: PhantomData<Rc<()>>,
}

impl NativeWindowInitializerGuard {
    pub(crate) fn new(
        window_id: WindowId,
        initializer: Option<Arc<dyn NativeWindowInitializer>>,
    ) -> Self {
        Self {
            initializer,
            window_id,
            armed: false,
            _owner_thread: PhantomData,
        }
    }

    pub(crate) fn initialize(
        &mut self,
        window: &(impl HasWindowHandle + HasDisplayHandle),
    ) -> Result<()> {
        if let Some(initializer) = &self.initializer {
            anyhow::ensure!(!self.armed, "native initializer already invoked");
            let raw_window = window
                .window_handle()
                .map_err(|error| anyhow::anyhow!("native window handle unavailable: {error}"))?
                .as_raw();
            let raw_display = window
                .display_handle()
                .map_err(|error| anyhow::anyhow!("native display handle unavailable: {error}"))?
                .as_raw();
            // Arm before calling user code so an error or unwind rolls back.
            self.armed = true;
            // SAFETY: native constructors own the live host, on its owning
            // thread, before the first native exposure or focus.
            unsafe {
                initializer.initialize(self.window_id, raw_window, raw_display)?;
            }
        }
        Ok(())
    }

    /// Resume rollback responsibility after a successful backend constructor.
    /// This covers central X11 mapping, without invoking initialize twice.
    pub(crate) fn resume(
        window_id: WindowId,
        initializer: Option<Arc<dyn NativeWindowInitializer>>,
    ) -> Self {
        let armed = initializer.is_some();
        Self {
            initializer,
            window_id,
            armed,
            _owner_thread: PhantomData,
        }
    }

    pub(crate) fn commit(&mut self) {
        self.armed = false;
    }
}

impl Drop for NativeWindowInitializerGuard {
    fn drop(&mut self) {
        if self.armed {
            if let Some(initializer) = &self.initializer {
                initializer.rollback(self.window_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use raw_window_handle::{DisplayHandle, HandleError, WindowHandle};
    use std::{num::NonZeroIsize, sync::Mutex};

    #[derive(Debug)]
    struct Recorder {
        events: Arc<Mutex<Vec<&'static str>>>,
        fail: bool,
        panic: bool,
    }
    impl NativeWindowInitializer for Recorder {
        unsafe fn initialize(
            &self,
            _: WindowId,
            _: RawWindowHandle,
            _: RawDisplayHandle,
        ) -> Result<()> {
            self.events.lock().unwrap().push("attach");
            assert!(!self.panic, "unit callback panic");
            anyhow::ensure!(!self.fail, "unit callback failure");
            Ok(())
        }
        fn rollback(&self, _: WindowId) {
            self.events.lock().unwrap().push("rollback");
        }
    }
    struct Host {
        events: Arc<Mutex<Vec<&'static str>>>,
        available: bool,
    }
    impl HasWindowHandle for Host {
        fn window_handle(&self) -> std::result::Result<WindowHandle<'_>, HandleError> {
            if !self.available {
                return Err(HandleError::Unavailable);
            }
            // Opaque unit fixture only. No adapter is invoked or pointer dereferenced.
            let raw = raw_window_handle::Win32WindowHandle::new(NonZeroIsize::new(1).unwrap());
            Ok(unsafe { WindowHandle::borrow_raw(raw.into()) })
        }
    }
    impl HasDisplayHandle for Host {
        fn display_handle(&self) -> std::result::Result<DisplayHandle<'_>, HandleError> {
            Ok(DisplayHandle::windows())
        }
    }
    impl Drop for Host {
        fn drop(&mut self) {
            self.events.lock().unwrap().push("destroy");
        }
    }

    fn recorder(
        events: &Arc<Mutex<Vec<&'static str>>>,
        fail: bool,
        panic: bool,
    ) -> Option<Arc<dyn NativeWindowInitializer>> {
        Some(Arc::new(Recorder {
            events: events.clone(),
            fail,
            panic,
        }))
    }

    #[test]
    fn callback_once_before_exposure_and_success_commits() {
        let events = Arc::new(Mutex::new(Vec::new()));
        {
            let host = Host {
                events: events.clone(),
                available: true,
            };
            let mut guard = NativeWindowInitializerGuard::new(
                WindowId::default(),
                recorder(&events, false, false),
            );
            guard.initialize(&host).unwrap();
            assert!(guard.initialize(&host).is_err());
            events.lock().unwrap().push("show");
            guard.commit();
        }
        assert_eq!(*events.lock().unwrap(), ["attach", "show", "destroy"]);
    }

    #[test]
    fn initialization_error_rolls_back_before_host_destruction() {
        let events = Arc::new(Mutex::new(Vec::new()));
        {
            let host = Host {
                events: events.clone(),
                available: true,
            };
            let mut guard = NativeWindowInitializerGuard::new(
                WindowId::default(),
                recorder(&events, true, false),
            );
            assert!(guard.initialize(&host).is_err());
        }
        assert_eq!(*events.lock().unwrap(), ["attach", "rollback", "destroy"]);
    }

    #[test]
    fn later_mapping_error_rolls_back_without_second_attachment() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let initializer = recorder(&events, false, false);
        {
            let host = Host {
                events: events.clone(),
                available: true,
            };
            {
                let mut backend =
                    NativeWindowInitializerGuard::new(WindowId::default(), initializer.clone());
                backend.initialize(&host).unwrap();
                backend.commit();
            }
            let _central = NativeWindowInitializerGuard::resume(WindowId::default(), initializer);
            events.lock().unwrap().push("map failure");
        }
        assert_eq!(
            *events.lock().unwrap(),
            ["attach", "map failure", "rollback", "destroy"]
        );
    }

    #[test]
    fn absent_handles_never_call_initializer() {
        let events = Arc::new(Mutex::new(Vec::new()));
        {
            let host = Host {
                events: events.clone(),
                available: false,
            };
            let mut guard = NativeWindowInitializerGuard::new(
                WindowId::default(),
                recorder(&events, false, false),
            );
            assert!(guard.initialize(&host).is_err());
        }
        assert_eq!(*events.lock().unwrap(), ["destroy"]);
    }

    #[test]
    fn default_none_does_not_require_handles() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let host = Host {
            events,
            available: false,
        };
        let mut guard = NativeWindowInitializerGuard::new(WindowId::default(), None);
        guard.initialize(&host).unwrap();
        guard.commit();
    }

    #[test]
    fn callback_unwind_releases_attachment_before_host() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let result = std::panic::catch_unwind(|| {
            let host = Host {
                events: events.clone(),
                available: true,
            };
            let mut guard = NativeWindowInitializerGuard::new(
                WindowId::default(),
                recorder(&events, false, true),
            );
            guard.initialize(&host).unwrap();
        });
        assert!(result.is_err());
        assert_eq!(*events.lock().unwrap(), ["attach", "rollback", "destroy"]);
    }

    #[test]
    fn retained_native_cleanup_releases_adopted_attachment_before_destruction() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let host = Host {
            events: events.clone(),
            available: true,
        };
        let initializer = recorder(&events, false, false);
        let cleanup = NativeWindowCleanup::new(WindowId::default(), initializer.clone());
        let mut guard = NativeWindowInitializerGuard::new(WindowId::default(), initializer);
        guard.initialize(&host).unwrap();
        guard.commit();
        cleanup.before_destroy();
        drop(host);
        assert_eq!(*events.lock().unwrap(), ["attach", "rollback", "destroy"]);
    }
}
