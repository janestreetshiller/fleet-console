use crate::{Bounds, Pixels};
use anyhow::{Result, ensure};

pub(crate) fn validate_request(bounds: Bounds<Pixels>) -> Result<()> {
    let rect = [
        bounds.origin.x.0,
        bounds.origin.y.0,
        bounds.size.width.0,
        bounds.size.height.0,
    ];
    ensure!(
        rect.iter().all(|value| value.is_finite()) && rect[2] > 0. && rect[3] > 0.,
        "window bounds must be finite with positive dimensions"
    );
    ensure!(
        (rect[0] + rect[2]).is_finite() && (rect[1] + rect[3]).is_finite(),
        "window bounds overflow logical coordinates"
    );
    Ok(())
}

/// Tracks deferred native requests without retaining a native host. Owner Drop
/// closes the guard before host destruction; a later task must check it before
/// sending any native message. New requests supersede previously queued ones.
#[derive(Default)]
#[cfg(any(
    target_os = "macos",
    target_os = "windows",
    feature = "wayland",
    feature = "test-support",
    test
))]
pub(super) struct DeferredPlacement {
    generation: u64,
    closed: bool,
}

/// Native Windows geometry ownership, independent of the menu rendering loop.
/// The command classification lasts only for the current DefWindowProc call.
#[derive(Default)]
#[cfg(any(target_os = "windows", feature = "test-support", test))]
pub(super) struct NativeGeometry {
    active: bool,
    resizing: Option<bool>,
    command: Option<bool>,
}

#[cfg(any(target_os = "windows", feature = "test-support", test))]
impl NativeGeometry {
    pub(super) fn classify_command(&mut self, resizing: Option<bool>) {
        self.command = resizing;
    }
    pub(super) fn begin(&mut self) -> Option<crate::WindowGeometryInteraction> {
        if self.active {
            return None;
        }
        self.active = true;
        self.resizing = self.command.take();
        Some(crate::WindowGeometryInteraction::Began {
            resizing: self.resizing,
        })
    }
    #[cfg(any(target_os = "windows", test))]
    pub(super) fn sizing(&mut self) {
        if self.active {
            self.resizing = Some(true);
        }
    }
    pub(super) fn end(&mut self) -> Option<crate::WindowGeometryInteraction> {
        if !self.active {
            return None;
        }
        self.active = false;
        self.resizing = None;
        Some(crate::WindowGeometryInteraction::Ended)
    }
    pub(super) fn active(&self) -> bool {
        self.active
    }
    pub(super) fn live_resize(&self) -> Option<bool> {
        if self.active {
            self.resizing
        } else {
            Some(false)
        }
    }
}
#[cfg(any(
    target_os = "macos",
    target_os = "windows",
    feature = "wayland",
    feature = "test-support",
    test
))]
impl DeferredPlacement {
    pub(super) fn queue(&mut self) -> Result<u64> {
        ensure!(!self.closed, "native window owner is closed");
        let Some(generation) = self.generation.checked_add(1) else {
            self.closed = true;
            anyhow::bail!("window placement generation exhausted");
        };
        self.generation = generation;
        Ok(self.generation)
    }
    pub(super) fn is_current(&self, generation: u64) -> bool {
        !self.closed && generation == self.generation
    }
    pub(super) fn is_open(&self) -> bool {
        !self.closed
    }
    /// Cancel old work without closing the owner, including a complete short
    /// native drag that starts and ends before its queued placement is polled.
    pub(super) fn invalidate(&mut self) -> Result<()> {
        self.queue().map(|_| ())
    }
    pub(super) fn close(&mut self) {
        self.closed = true;
    }
}

/// Preserve the actual Wayland configure state even when dimensions do not
/// change or a resize frame is throttled. Initial false is not an End event.
#[cfg(any(
    all(any(target_os = "linux", target_os = "freebsd"), feature = "wayland"),
    test
))]
pub(super) fn configure_resize_transition(
    previous: &mut Option<bool>,
    resizing: bool,
) -> Option<crate::WindowGeometryInteraction> {
    let event = match (*previous, resizing) {
        (Some(true), false) => Some(crate::WindowGeometryInteraction::Ended),
        (None | Some(false), true) => Some(crate::WindowGeometryInteraction::Began {
            resizing: Some(true),
        }),
        _ => None,
    };
    *previous = Some(resizing);
    event
}

/// Native bindings may omit style bits. Preserve the complete observed mask
/// rather than reconstructing it through a truncating enum conversion.
#[cfg(any(target_os = "macos", test))]
pub(super) fn with_native_style_bit(mask: usize, flag: usize, enabled: bool) -> usize {
    if enabled { mask | flag } else { mask & !flag }
}

/// Checked conversion matching GPUI's existing round-to-device-pixels rule.
/// Casting floating coordinates directly would silently saturate native ints.
#[cfg(any(
    target_os = "windows",
    target_os = "linux",
    target_os = "freebsd",
    test
))]
pub(super) fn device_rect(bounds: Bounds<Pixels>, scale: f32) -> Result<[i32; 4]> {
    validate_request(bounds)?;
    ensure!(scale.is_finite() && scale > 0., "invalid window scale");
    let values = [
        bounds.origin.x.0,
        bounds.origin.y.0,
        bounds.size.width.0,
        bounds.size.height.0,
    ]
    .map(|value| (f64::from(value) * f64::from(scale)).round());
    ensure!(
        values.iter().all(|value| {
            value.is_finite() && *value >= f64::from(i32::MIN) && *value <= f64::from(i32::MAX)
        }) && values[2] >= 1.
            && values[3] >= 1.,
        "window bounds cannot be represented in native pixels"
    );
    let rect = values.map(|value| value as i32);
    ensure!(
        rect[0].checked_add(rect[2]).is_some() && rect[1].checked_add(rect[3]).is_some(),
        "native window edges overflow"
    );
    Ok(rect)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{point, px, size};
    #[test]
    fn placement_refuses_invalid_geometry_and_native_overflow() {
        for width in [0., -1., f32::NAN, f32::INFINITY] {
            assert!(
                validate_request(Bounds::new(point(px(0.), px(0.)), size(px(width), px(10.))))
                    .is_err()
            );
        }
        let bounds = Bounds::new(point(px(-100.), px(20.)), size(px(400.), px(300.)));
        assert_eq!(device_rect(bounds, 1.5).unwrap(), [-150, 30, 600, 450]);
        assert!(device_rect(bounds, 0.).is_err());
        assert!(device_rect(bounds, f32::MAX).is_err());
        assert!(
            device_rect(
                Bounds::new(point(px(i32::MAX as f32), px(0.)), size(px(10.), px(10.))),
                1.
            )
            .is_err()
        );
        assert!(
            device_rect(
                Bounds::new(point(px(0.), px(0.)), size(px(0.01), px(10.))),
                1.
            )
            .is_err()
        );
    }
    #[test]
    fn closing_owner_and_newer_request_cancel_queued_work() {
        let mut guard = DeferredPlacement::default();
        let first = guard.queue().unwrap();
        assert!(guard.is_current(first));
        let second = guard.queue().unwrap();
        assert!(!guard.is_current(first));
        assert!(guard.is_current(second));
        guard.close();
        assert!(!guard.is_current(second));
        assert!(guard.queue().is_err());
    }
    #[test]
    fn exhausted_generation_cannot_reauthorize_old_work() {
        let mut guard = DeferredPlacement {
            generation: u64::MAX,
            closed: false,
        };
        assert!(guard.queue().is_err());
        assert!(!guard.is_current(0));
        assert!(!guard.is_current(u64::MAX));
    }
    #[test]
    fn short_native_drag_invalidates_work_without_closing_the_owner() {
        let mut guard = DeferredPlacement::default();
        let before_drag = guard.queue().unwrap();
        guard.invalidate().unwrap();
        // The drag has already ended; checking only a current native bool
        // would allow the stale task to snap the window back.
        assert!(!guard.is_current(before_drag));
        assert!(guard.is_open());
        let after_drag = guard.queue().unwrap();
        assert!(guard.is_current(after_drag));
        guard.close();
        assert!(guard.invalidate().is_err());
        assert!(!guard.is_open());
    }
    #[test]
    fn native_geometry_distinguishes_move_resize_and_unclassified_interactions() {
        use crate::WindowGeometryInteraction::{Began, Ended};
        let mut geometry = NativeGeometry::default();
        assert_eq!(geometry.live_resize(), Some(false));
        geometry.classify_command(Some(false));
        assert_eq!(
            geometry.begin(),
            Some(Began {
                resizing: Some(false)
            })
        );
        assert!(geometry.active());
        assert_eq!(geometry.live_resize(), Some(false));
        assert_eq!(geometry.end(), Some(Ended));
        // No dimensions need change for Begin/End delivery.
        assert_eq!(geometry.end(), None);
        assert_eq!(geometry.begin(), Some(Began { resizing: None }));
        assert_eq!(geometry.live_resize(), None);
        assert_eq!(geometry.begin(), None);
        geometry.sizing();
        assert_eq!(geometry.live_resize(), Some(true));
        assert_eq!(geometry.end(), Some(Ended));
        geometry.classify_command(Some(true));
        assert_eq!(
            geometry.begin(),
            Some(Began {
                resizing: Some(true)
            })
        );
    }
    #[test]
    fn canceled_native_command_cannot_classify_an_unrelated_later_drag() {
        let mut geometry = NativeGeometry::default();
        geometry.classify_command(Some(true));
        // DefWindowProc returned without entering its modal geometry loop.
        geometry.classify_command(None);
        assert_eq!(
            geometry.begin(),
            Some(crate::WindowGeometryInteraction::Began { resizing: None })
        );
        assert_eq!(geometry.live_resize(), None);
    }
    #[test]
    fn native_configure_transitions_do_not_require_size_changes_or_timer_ticks() {
        let mut previous = None;
        assert_eq!(configure_resize_transition(&mut previous, false), None);
        assert_eq!(previous, Some(false));
        assert_eq!(
            configure_resize_transition(&mut previous, true),
            Some(crate::WindowGeometryInteraction::Began {
                resizing: Some(true)
            })
        );
        assert_eq!(configure_resize_transition(&mut previous, true), None);
        assert_eq!(
            configure_resize_transition(&mut previous, false),
            Some(crate::WindowGeometryInteraction::Ended)
        );
        assert_eq!(previous, Some(false));
    }
    #[test]
    fn native_style_toggle_preserves_nonactivating_panel_and_unknown_bits() {
        let resize = 1 << 3;
        let nonactivating_panel = 1 << 7;
        let future_native_bit = 1usize << (usize::BITS - 1);
        let original = 1 | nonactivating_panel | future_native_bit;
        let enabled = with_native_style_bit(original, resize, true);
        assert_eq!(enabled & !resize, original);
        assert_eq!(enabled & nonactivating_panel, nonactivating_panel);
        assert_eq!(enabled & future_native_bit, future_native_bit);
        assert_eq!(with_native_style_bit(enabled, resize, false), original);
    }
}
