//! Actual Window calls against controlled TestPlatform constraints. No OS proof.
use super::*;
use crate::{MinimumSizeSupport, TestAppContext, div};

struct MinimumOwner;
impl Render for MinimumOwner {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

#[test]
fn outer_minimum_is_queued_and_distinct_from_initial_content_with_borders() {
    let mut cx = TestAppContext::single();
    let window = cx.add_window(|_, _| MinimumOwner);
    let native = cx.test_window(*window);
    {
        let mut state = native.0.lock();
        state.minimum_content = Some(size(px(100.), px(200.)));
        state.minimum_border = [10, 30];
    }
    let initial = cx
        .update_window(*window, |_, window, _| {
            let initial = window.bounds();
            let old = window.minimum_frame_size().unwrap().unwrap();
            assert_eq!(old.size, size(px(105.), px(215.)));
            assert_eq!(
                window
                    .set_minimum_frame_size(size(px(440.1), px(104.1)))
                    .unwrap(),
                MinimumSizeSupport::NativeTracking
            );
            assert_eq!(
                window.minimum_frame_size().unwrap().unwrap(),
                old,
                "an accepted request is not observed policy"
            );
            assert_eq!(window.bounds(), initial);
            initial
        })
        .unwrap();
    cx.background_executor.run_until_parked();
    cx.update_window(*window, |_, window, _| {
        assert_eq!(
            window.minimum_frame_size().unwrap().unwrap().size,
            size(px(440.5), px(104.5))
        );
        assert_eq!(
            window.bounds(),
            initial,
            "updating tracking policy must not mutate the frame"
        );
        assert_eq!(window.resizability().unwrap(), Some(true));
    })
    .unwrap();
}

#[test]
fn rejected_minimum_has_no_fallback_and_new_requests_supersede_only_minimum_work() {
    let mut cx = TestAppContext::single();
    let window = cx.add_window(|_, _| MinimumOwner);
    let requested = Bounds::new(point(px(10.), px(20.)), size(px(500.), px(700.)));
    cx.update_window(*window, |_, window, _| {
        window
            .set_minimum_frame_size(size(px(440.), px(104.)))
            .unwrap();
        window
            .set_minimum_frame_size(size(px(500.), px(350.)))
            .unwrap();
        assert!(
            window
                .set_minimum_frame_size(size(px(f32::NAN), px(312.)))
                .is_err()
        );
        assert!(window.minimum_frame_size().unwrap().is_none());
        window.request_bounds(requested).unwrap();
    })
    .unwrap();
    cx.background_executor.run_until_parked();
    cx.update_window(*window, |_, window, _| {
        assert_eq!(
            window.minimum_frame_size().unwrap().unwrap().size,
            size(px(500.), px(350.))
        );
        assert_eq!(
            window.bounds(),
            requested,
            "minimum tasks must not cancel unrelated placement"
        );
    })
    .unwrap();
}

#[test]
fn completed_native_drag_cancels_old_minimum_even_before_executor_tick() {
    let mut cx = TestAppContext::single();
    let window = cx.add_window(|_, _| MinimumOwner);
    let mut native = cx.test_window(*window);
    cx.update_window(*window, |_, window, _| {
        window
            .set_minimum_frame_size(size(px(500.), px(350.)))
            .unwrap();
    })
    .unwrap();
    native.simulate_geometry_interaction(WindowGeometryInteraction::Began {
        resizing: Some(true),
    });
    cx.update_window(*window, |_, window, _| {
        assert!(
            window
                .set_minimum_frame_size(size(px(440.), px(104.)))
                .is_err()
        );
    })
    .unwrap();
    native.simulate_geometry_interaction(WindowGeometryInteraction::Ended);
    cx.background_executor.run_until_parked();
    cx.update_window(*window, |_, window, _| {
        assert!(
            window.minimum_frame_size().unwrap().is_none(),
            "old minimum cannot be silently restored after the completed drag"
        );
        window
            .set_minimum_frame_size(size(px(440.), px(312.)))
            .unwrap();
    })
    .unwrap();
    cx.background_executor.run_until_parked();
    cx.update_window(*window, |_, window, _| {
        assert_eq!(
            window.minimum_frame_size().unwrap().unwrap().size,
            size(px(440.), px(312.))
        );
    })
    .unwrap();
}

#[test]
fn unsupported_constraint_does_not_claim_observation_or_change_bounds() {
    let mut cx = TestAppContext::single();
    let window = cx.add_window(|_, _| MinimumOwner);
    cx.test_window(*window).0.lock().minimum_support = None;
    let initial = cx
        .update_window(*window, |_, window, _| {
            assert!(
                window
                    .set_minimum_frame_size(size(px(440.), px(312.)))
                    .is_err()
            );
            assert!(window.minimum_frame_size().unwrap().is_none());
            window.bounds()
        })
        .unwrap();
    cx.background_executor.run_until_parked();
    cx.update_window(*window, |_, window, _| assert_eq!(window.bounds(), initial))
        .unwrap();
}

#[test]
fn removing_actual_window_cancels_queued_minimum_despite_retained_test_handle() {
    let mut cx = TestAppContext::single();
    let window = cx.add_window(|_, _| MinimumOwner);
    let native = cx.test_window(*window);
    cx.update_window(*window, |_, window, _| {
        window
            .set_minimum_frame_size(size(px(500.), px(350.)))
            .unwrap();
        window.remove_window();
    })
    .unwrap();
    cx.background_executor.run_until_parked();
    assert!(
        native.minimum_frame_size().is_err(),
        "retained fixture handles cannot claim a closed native owner"
    );
}
