//! Actual Window draw/activation fixtures, without native GPU/input acceptance.
use super::*;
use crate::{TestAppContext, canvas, div};
use std::cell::RefCell;

struct Candidate {
    captured: Rc<RefCell<Vec<FrameActivationToken>>>,
    fail_late_paint: Rc<Cell<bool>>,
    defer_activation: bool,
}
impl Render for Candidate {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        if self.defer_activation {
            window.defer_frame_activation();
        }
        let captured = self.captured.clone();
        let fail = self.fail_late_paint.clone();
        div().size_full().bg(crate::rgb(0x235040)).child(
            canvas(
                move |_, window, _| {
                    let token = window.candidate_frame_token().unwrap();
                    assert!(!window.is_frame_activated(token));
                    captured.borrow_mut().push(token);
                    token
                },
                move |_, token, window, _| {
                    assert!(!window.is_frame_activated(token));
                    assert!(window.candidate_frame_token().is_err());
                    if fail.get() {
                        window
                            .next_frame
                            .scene
                            .fail_contour("fixture late paint refusal");
                    }
                },
            )
            .size_full(),
        )
    }
}
fn candidate(
    cx: &mut TestAppContext,
) -> (
    WindowHandle<Candidate>,
    Rc<RefCell<Vec<FrameActivationToken>>>,
    Rc<Cell<bool>>,
) {
    let captured = Rc::new(RefCell::new(vec![]));
    let fail = Rc::new(Cell::new(false));
    let handle = cx.add_window({
        let captured = captured.clone();
        let fail = fail.clone();
        move |_, _| Candidate {
            captured,
            fail_late_paint: fail,
            defer_activation: false,
        }
    });
    (handle, captured, fail)
}
#[test]
fn token_activates_only_after_actual_frame_swap_and_supersedes_previous_draw() {
    let mut cx = TestAppContext::single();
    let (handle, captured, _) = candidate(&mut cx);
    cx.update_window(*handle, |_, window, app| {
        assert!(window.candidate_frame_token().is_err());
        window.draw(app).clear();
        let first = *captured.borrow().last().unwrap();
        assert!(window.is_frame_activated(first));
        window.refresh();
        window.draw(app).clear();
        let second = *captured.borrow().last().unwrap();
        assert_ne!(first, second);
        assert!(!window.is_frame_activated(first));
        assert!(window.is_frame_activated(second));
        assert!(window.candidate_frame_token().is_err());
    })
    .unwrap();
}
#[test]
fn visible_resize_keeps_one_buffer_but_never_the_old_input_owner() {
    let mut cx = TestAppContext::single();
    let (handle, captured, _) = candidate(&mut cx);
    cx.update_window(*handle, |_, window, app| {
        window.viewport_size = size(px(764.), px(531.));
        window.draw(app).clear();
        window.present();
        window.retain_presented_frame_for_resize();
        assert!(!window.input_frame_ready());
    }).unwrap();
    let original = *captured.borrow().last().unwrap();
    handle.update(&mut cx, |view, _, _| view.defer_activation = true).unwrap();
    cx.update_window(*handle, |_, window, app| {
        for viewport in [size(px(1176.), px(624.)), size(px(764.), px(531.)), size(px(1176.), px(624.))] {
            window.viewport_size = viewport;
            window.refresh();
            window.draw(app).clear();
            window.present();
            assert!(window.cleared_viewport.get().is_none());
            assert!(!window.is_frame_activated(original));
            assert!(!window.input_frame_ready());
        }
    }).unwrap();
    handle.update(&mut cx, |view, _, _| view.defer_activation = false).unwrap();
    cx.update_window(*handle, |_, window, app| {
        window.refresh();
        window.draw(app).clear();
        window.present();
        assert!(window.activated_viewport_matches());
        assert!(!window.retain_resize_buffer.get());
        assert!(window.input_frame_ready());
    }).unwrap();
}

#[test]
fn resized_window_does_not_present_or_activate_the_old_viewport() {
    let mut cx = TestAppContext::single();
    let (handle, captured, _) = candidate(&mut cx);
    let workspace = size(px(1240.), px(740.));
    let launcher = size(px(440.), px(104.));
    let old = cx
        .update_window(*handle, |_, window, app| {
            window.viewport_size = workspace;
            window.draw(app).clear();
            let old = *captured.borrow().last().unwrap();
            assert!(window.is_frame_activated(old));
            window.retire_frame_before_external_resize().unwrap();
            assert_eq!(window.cleared_viewport.get(), Some((workspace, window.scale_factor)));
            assert!(!window.input_frame_ready());
            old
        })
        .unwrap();
    handle
        .update(&mut cx, |view, _, _| view.defer_activation = true)
        .unwrap();
    cx.update_window(*handle, |_, window, app| {
        window.viewport_size = launcher;
        window.refresh();
        window.draw_and_present(app);
        assert_eq!(
            window.activated_viewport,
            Some((workspace, window.scale_factor))
        );
        assert_eq!(
            window.cleared_viewport.get(),
            Some((launcher, window.scale_factor))
        );
        assert!(!window.is_frame_activated(old));
        assert!(!window.input_frame_ready());
    })
    .unwrap();
    handle
        .update(&mut cx, |view, _, _| view.defer_activation = false)
        .unwrap();
    cx.update_window(*handle, |_, window, app| {
        window.refresh();
        window.draw(app).clear();
        window.present();
        assert!(window.activated_viewport_matches());
        assert!(window.cleared_viewport.get().is_none());
        assert!(window.input_frame_ready());
    })
    .unwrap();
}

#[test]
fn late_paint_failure_never_activates_prepaint_token_or_publishes_retained_scene() {
    let mut cx = TestAppContext::single();
    let (handle, captured, fail) = candidate(&mut cx);
    cx.update_window(*handle, |_, window, app| {
        window.draw(app).clear();
        let first = *captured.borrow().last().unwrap();
        assert!(window.is_frame_activated(first));
        fail.set(true);
        window.refresh();
        window.draw(app).clear();
        let failed = *captured.borrow().last().unwrap();
        assert!(matches!(
            window.contour_preparation_status(),
            crate::ContourPreparationStatus::Failed(_)
        ));
        assert!(!window.is_frame_activated(failed));
        assert!(!window.is_frame_activated(first));
        assert!(!window.needs_present.get());
        fail.set(false);
        window.refresh();
        window.draw(app).clear();
        let repaired = *captured.borrow().last().unwrap();
        assert!(window.is_frame_activated(repaired));
        assert!(!window.is_frame_activated(failed));
    })
    .unwrap();
}
#[test]
fn different_window_removed_owner_or_unsettled_input_refuses_activated_token() {
    let mut cx = TestAppContext::single();
    let (first, captured, _) = candidate(&mut cx);
    let (other, _, _) = candidate(&mut cx);
    let token = cx
        .update_window(*first, |_, window, app| {
            window.draw(app).clear();
            *captured.borrow().last().unwrap()
        })
        .unwrap();
    cx.update_window(*other, |_, window, app| {
        window.draw(app).clear();
        assert!(!window.is_frame_activated(token));
    })
    .unwrap();
    cx.update_window(*first, |_, window, _| {
        assert!(window.is_frame_activated(token));
        window.input_owner_change = InputOwnerChangeStatus::WaitingForNativeUnmark {
            owner: None,
            proposed: None,
            reason: "fixture".into(),
        };
        assert!(!window.is_frame_activated(token));
        window.input_owner_change = InputOwnerChangeStatus::Stable;
        window.removed = true;
        assert!(!window.is_frame_activated(token));
        window.removed = false;
    })
    .unwrap();
}

// Execute the exact callback list drained by the platform frame handler. The
// TestPlatform has no compositor; this exercises Window scheduling custody.
fn next_frame(window: &mut Window, app: &mut App) {
    let callbacks = window.next_frame_callbacks.take();
    for callback in callbacks {
        callback(window, app);
    }
}

#[test]
fn animation_frame_outside_draw_refreshes_the_window_on_the_next_frame() {
    let mut cx = TestAppContext::single();
    let (handle, _, _) = candidate(&mut cx);
    cx.update_window(*handle, |_, window, app| {
        window.draw(app).clear();
        assert!(window.rendered_entity_stack.is_empty());
        assert!(window.invalidator.not_drawing());
        assert!(!window.invalidator.is_dirty());
        assert!(!window.refreshing);
        window.request_animation_frame();
        assert!(!window.invalidator.is_dirty());
        next_frame(window, app);
        assert!(window.invalidator.is_dirty());
        assert!(window.refreshing);
    })
    .unwrap();
}

#[test]
fn animation_frame_requested_from_next_frame_callback_refreshes_without_a_view() {
    let mut cx = TestAppContext::single();
    let (handle, _, _) = candidate(&mut cx);
    cx.update_window(*handle, |_, window, app| {
        window.draw(app).clear();
        window.on_next_frame(|window, _| window.request_animation_frame());
        next_frame(window, app);
        assert!(!window.invalidator.is_dirty());
        assert_eq!(window.next_frame_callbacks.borrow().len(), 1);
        next_frame(window, app);
        assert!(window.invalidator.is_dirty());
        assert!(window.refreshing);
    })
    .unwrap();
}

struct AnimationCandidate {
    request_in_paint: bool,
    mouse_calls: Rc<Cell<usize>>,
}
impl Render for AnimationCandidate {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let request_in_paint = self.request_in_paint;
        let mouse_calls = self.mouse_calls.clone();
        div().size_full().child(
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    if request_in_paint {
                        window.request_animation_frame();
                    }
                    window.on_mouse_event::<crate::MouseDownEvent>(move |_, phase, window, _| {
                        if phase == DispatchPhase::Bubble {
                            assert!(window.rendered_entity_stack.is_empty());
                            assert!(window.invalidator.not_drawing());
                            mouse_calls.set(mouse_calls.get() + 1);
                            window.request_animation_frame();
                        }
                    });
                },
            )
            .size_full(),
        )
    }
}

#[test]
fn animation_frame_requested_by_native_mouse_listener_uses_window_fallback() {
    let mut cx = TestAppContext::single();
    let mouse_calls = Rc::new(Cell::new(0));
    let handle = cx.add_window({
        let mouse_calls = mouse_calls.clone();
        move |_, _| AnimationCandidate {
            request_in_paint: false,
            mouse_calls,
        }
    });
    cx.update_window(*handle, |_, window, app| {
        window.draw(app).clear();
        window.dispatch_event(
            PlatformInput::MouseDown(crate::MouseDownEvent {
                button: MouseButton::Left,
                position: point(px(1.), px(1.)),
                click_count: 1,
                ..Default::default()
            }),
            app,
        );
        assert_eq!(mouse_calls.get(), 1);
        assert!(!window.invalidator.is_dirty());
        next_frame(window, app);
        assert!(window.invalidator.is_dirty());
        assert!(window.refreshing);
    })
    .unwrap();
}

#[test]
fn animation_frame_requested_during_view_paint_notifies_its_actual_view() {
    let mut cx = TestAppContext::single();
    let notifications = Rc::new(Cell::new(0));
    let handle = cx.add_window(|_, _| AnimationCandidate {
        request_in_paint: true,
        mouse_calls: Rc::new(Cell::new(0)),
    });
    let subscription = cx
        .update_window(*handle, |_, window, app| {
            let entity = window.root::<AnimationCandidate>().unwrap().unwrap();
            let notifications = notifications.clone();
            let subscription = app.observe(&entity, move |_, _| {
                notifications.set(notifications.get() + 1);
            });
            assert!(!window.refreshing);
            assert!(!window.next_frame_callbacks.borrow().is_empty());
            next_frame(window, app);
            assert!(
                !window.refreshing,
                "view scheduling must retain the scoped notification"
            );
            subscription
        })
        .unwrap();
    assert_eq!(notifications.get(), 1);
    drop(subscription);
}

#[test]
fn native_handoff_retains_the_entire_frame_until_a_complete_candidate_can_activate() {
    let mut cx = TestAppContext::single();
    let (handle, captured, _) = candidate(&mut cx);
    let (first, scene_len, dispatch_root, hitboxes) = cx.update_window(*handle, |_, window, app| {
        window.draw(app).clear();
        (
            *captured.borrow().last().unwrap(),
            window.rendered_frame.scene.len(),
            window.rendered_frame.dispatch_tree.root_node_id(),
            window.rendered_frame.hitboxes.len(),
        )
    }).unwrap();
    assert!(scene_len > 0, "the retained scene must contain actual paint");
    handle.update(&mut cx, |candidate, window, cx| {
        candidate.defer_activation = true;
        window.defer_frame_activation();
        assert!(!window.input_frame_ready());
        cx.notify();
    }).unwrap();
    cx.update_window(*handle, |_, window, app| {
        window.draw(app).clear();
        let deferred = *captured.borrow().last().unwrap();
        assert_ne!(first, deferred);
        assert!(!window.is_frame_activated(first));
        assert!(!window.is_frame_activated(deferred));
        assert_eq!(window.rendered_frame.scene.len(), scene_len);
        assert_eq!(window.rendered_frame.dispatch_tree.root_node_id(), dispatch_root);
        assert_eq!(window.rendered_frame.hitboxes.len(), hitboxes);
        assert!(!window.input_frame_ready());
        assert!(!window.needs_present.get());
        assert!(!window.invalidator.is_dirty(), "deferral must not form a repaint loop");
    }).unwrap();
    handle.update(&mut cx, |candidate, _, cx| {
        candidate.defer_activation = false;
        cx.notify();
    }).unwrap();
    cx.update_window(*handle, |_, window, app| {
        window.draw(app).clear();
        let next = *captured.borrow().last().unwrap();
        assert!(window.is_frame_activated(next));
        assert!(!window.is_frame_activated(first));
        assert!(window.input_frame_ready());
    }).unwrap();
}

#[test]
fn native_configure_retires_old_action_geometry_before_replacement_paint() {
    let mut cx = TestAppContext::single();
    let (handle, captured, _) = candidate(&mut cx);
    let token = cx.update_window(*handle, |_, window, app| {
        window.draw(app).clear();
        *captured.borrow().last().unwrap()
    }).unwrap();
    let retired_before_paint = Rc::new(Cell::new(false));
    let observation = handle.update(&mut cx, |_, window, cx| {
        let retired_before_paint = retired_before_paint.clone();
        cx.observe_window_bounds(window, move |_, window, _| {
            assert!(!window.input_frame_ready());
            assert!(!window.is_frame_activated(token));
            retired_before_paint.set(true);
        })
    }).unwrap();
    cx.test_window(*handle).simulate_resize(size(px(731.), px(509.)));
    assert!(retired_before_paint.get());
    cx.update_window(*handle, |_, window, app| {
        window.draw(app).clear();
        assert!(window.input_frame_ready());
        assert!(!window.is_frame_activated(token));
        assert!(window.is_frame_activated(*captured.borrow().last().unwrap()));
    }).unwrap();
    drop(observation);
}
