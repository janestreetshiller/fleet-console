//! TestPlatform exercises actual Window observers and queued placement custody.
//! These fixtures do not establish an OS resize grip or native compositor result.
use super::*;
use crate::{TestAppContext, div};

#[derive(Default)]
struct ResizeEvidence {
    events: Vec<(WindowGeometryInteraction, Option<bool>, Bounds<Pixels>)>,
    managed_sizes: Vec<Size<Pixels>>,
}
struct ResizeOwner {
    _subscriptions: [Subscription; 2],
}
impl ResizeOwner {
    fn new(
        evidence: Rc<RefCell<ResizeEvidence>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let transitions = {
            let evidence = evidence.clone();
            cx.observe_window_geometry_interaction(window, move |_, event, window, _| {
                evidence.borrow_mut().events.push((
                    event,
                    window.is_in_live_resize().unwrap(),
                    window.bounds(),
                ));
            })
            .unwrap()
        };
        let bounds = cx.observe_window_bounds(window, move |_, window, _| {
            if window.is_in_live_resize().unwrap() == Some(true) {
                evidence
                    .borrow_mut()
                    .managed_sizes
                    .push(window.bounds().size);
            }
        });
        Self {
            _subscriptions: [transitions, bounds],
        }
    }
}
impl Render for ResizeOwner {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

#[test]
fn native_short_drag_delivers_synchronous_endpoints_and_cancels_queued_placement() {
    let mut cx = TestAppContext::single();
    let evidence = Rc::new(RefCell::new(ResizeEvidence::default()));
    let window = cx.add_window({
        let evidence = evidence.clone();
        move |window, cx| ResizeOwner::new(evidence, window, cx)
    });
    let old = cx
        .update_window(*window, |_, window, _| window.bounds())
        .unwrap();
    let queued = Bounds::new(point(px(80.), px(90.)), size(px(600.), px(800.)));
    cx.update_window(*window, |_, window, _| {
        window.request_bounds(queued).unwrap()
    })
    .unwrap();
    let mut native = cx.test_window(*window);
    native.simulate_geometry_interaction(WindowGeometryInteraction::Began {
        resizing: Some(true),
    });
    // Begin is observed before any executor tick or dimension change.
    assert_eq!(evidence.borrow().events.len(), 1);
    assert_eq!(
        evidence.borrow().events[0],
        (
            WindowGeometryInteraction::Began {
                resizing: Some(true)
            },
            Some(true),
            old
        )
    );
    let hand_size = size(px(473.), px(691.));
    native.simulate_resize(hand_size);
    native.simulate_geometry_interaction(WindowGeometryInteraction::Ended);
    assert_eq!(evidence.borrow().events.len(), 2);
    assert_eq!(
        evidence.borrow().events[1].0,
        WindowGeometryInteraction::Ended
    );
    assert_eq!(evidence.borrow().events[1].1, Some(false));
    cx.background_executor.run_until_parked();
    cx.update_window(*window, |_, window, _| {
        assert_eq!(window.bounds(), Bounds::new(old.origin, hand_size));
        assert_ne!(
            window.bounds(),
            queued,
            "the completed native drag must invalidate old work"
        );
    })
    .unwrap();
    assert_eq!(evidence.borrow().managed_sizes, vec![hand_size]);
}

#[test]
fn native_unchanged_move_and_unknown_drag_never_record_managed_resize_dimensions() {
    let mut cx = TestAppContext::single();
    let evidence = Rc::new(RefCell::new(ResizeEvidence::default()));
    let window = cx.add_window({
        let evidence = evidence.clone();
        move |window, cx| ResizeOwner::new(evidence, window, cx)
    });
    let mut native = cx.test_window(*window);
    for resizing in [Some(false), None] {
        native.simulate_geometry_interaction(WindowGeometryInteraction::Began { resizing });
        cx.update_window(*window, |_, window, _| {
            assert_eq!(window.is_in_live_resize().unwrap(), resizing);
            assert!(window.request_bounds(window.bounds()).is_err());
            assert!(window.set_resizable(false).is_err());
        })
        .unwrap();
        // Real native bounds delivery is possible even when ownership is move
        // or unclassified; the observer must not invent managed resize evidence.
        native.simulate_resize(size(px(457.), px(613.)));
        native.simulate_geometry_interaction(WindowGeometryInteraction::Ended);
    }
    assert_eq!(evidence.borrow().events.len(), 4);
    assert!(evidence.borrow().managed_sizes.is_empty());
}

#[test]
fn accepted_programmatic_placement_and_style_are_observed_without_native_resize_claims() {
    let mut cx = TestAppContext::single();
    let evidence = Rc::new(RefCell::new(ResizeEvidence::default()));
    let window = cx.add_window({
        let evidence = evidence.clone();
        move |window, cx| ResizeOwner::new(evidence, window, cx)
    });
    let requested = Bounds::new(point(px(10.), px(20.)), size(px(431.), px(647.)));
    cx.update_window(*window, |_, window, _| {
        window.set_resizable(false).unwrap();
        assert_eq!(window.resizability().unwrap(), Some(false));
        window.set_resizable(true).unwrap();
        assert_eq!(window.resizability().unwrap(), Some(true));
        window.request_bounds(requested).unwrap();
        assert_ne!(
            window.bounds(),
            requested,
            "queued success is not observed bounds"
        );
    })
    .unwrap();
    cx.background_executor.run_until_parked();
    cx.update_window(*window, |_, window, _| {
        assert_eq!(window.bounds(), requested);
        assert_eq!(window.is_in_live_resize().unwrap(), Some(false));
    })
    .unwrap();
    assert!(evidence.borrow().events.is_empty());
    assert!(evidence.borrow().managed_sizes.is_empty());
}

#[test]
fn reentrant_native_delivery_failure_is_observable_and_never_resumes_old_placement() {
    let mut cx = TestAppContext::single();
    let evidence = Rc::new(RefCell::new(ResizeEvidence::default()));
    let window = cx.add_window({
        let evidence = evidence.clone();
        move |window, cx| ResizeOwner::new(evidence, window, cx)
    });
    let mut native = cx.test_window(*window);
    let initial = cx
        .update_window(*window, |_, window, _| {
            let initial = window.bounds();
            window
                .request_bounds(Bounds::new(
                    point(px(99.), px(99.)),
                    size(px(501.), px(701.)),
                ))
                .unwrap();
            // App is deliberately borrowed, as during a reentrant native callback.
            native.simulate_geometry_interaction(WindowGeometryInteraction::Began {
                resizing: Some(true),
            });
            native.simulate_geometry_interaction(WindowGeometryInteraction::Ended);
            assert!(window.is_in_live_resize().is_err());
            assert!(window.request_bounds(initial).is_err());
            assert!(window.set_resizable(false).is_err());
            window.resize(size(px(321.), px(456.)));
            initial
        })
        .unwrap();
    cx.background_executor.run_until_parked();
    cx.update_window(*window, |_, window, _| {
        assert_eq!(window.bounds(), initial);
        assert!(window.is_in_live_resize().is_err());
    })
    .unwrap();
    assert!(
        evidence.borrow().events.is_empty(),
        "failed delivery cannot be claimed as observed"
    );
}
