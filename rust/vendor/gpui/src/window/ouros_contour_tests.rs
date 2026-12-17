//! TestPlatform exercises real Window activation and native-handler ownership.
//! These fixtures make no claim about an OS compositor, IME or input device.
use super::*;
use crate::{PaintContour, TestAppContext, UTF16Selection, canvas, div};
use std::{cell::RefCell, sync::Barrier};

crate::actions!(ouros_contour_fixture, [Quit, Navigate]);

struct StartupCandidate {
    focus: FocusHandle,
    navigations: Rc<Cell<usize>>,
    view_quits: Rc<Cell<usize>>,
}
impl Render for StartupCandidate {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let navigations = self.navigations.clone();
        let view_quits = self.view_quits.clone();
        div()
            .track_focus(&self.focus)
            .key_context("StartupCandidate")
            .on_action(move |_: &Navigate, _, _| navigations.set(navigations.get() + 1))
            .on_action(move |_: &Quit, _, cx| {
                view_quits.set(view_quits.get() + 1);
                cx.propagate();
            })
    }
}

#[test]
fn startup_queries_refuse_window_actions_before_first_draw_and_keep_global_quit() {
    let mut cx = TestAppContext::single();
    cx.update(|app| app.on_action::<Quit>(|_, _| {}));
    let navigations = Rc::new(Cell::new(0));
    let view_quits = Rc::new(Cell::new(0));
    let handle = cx.add_window(move |window, cx| {
        let focus = cx.focus_handle();
        window.focus(&focus);
        assert_eq!(window.rendered_frame.dispatch_tree.len(), 0);
        assert!(!window.input_frame_ready());
        assert!(!window.is_action_available(&Navigate, cx));
        assert!(!window.is_action_available(&Quit, cx));
        assert!(window.context_stack().is_empty());
        assert!(window.context_stack_for_focus_handle(&focus).is_none());
        assert!(window.bindings_for_action_in(&Navigate, &focus).is_empty());
        assert!(
            window
                .highest_precedence_binding_for_action_in(&Navigate, &focus)
                .is_none()
        );
        let available = window.available_actions(cx);
        assert!(available.iter().any(|action| action.partial_eq(&Quit)));
        assert!(!available.iter().any(|action| action.partial_eq(&Navigate)));
        // App menu validation keeps its actual global handler even while the
        // active native host has not acquired a registered element tree.
        assert!(cx.is_action_available(&Quit));
        assert!(!cx.is_action_available(&Navigate));
        StartupCandidate {
            focus,
            navigations,
            view_quits,
        }
    });
    cx.update_window(*handle, |_, window, app| {
        assert!(window.input_frame_ready());
        assert!(window.is_action_available(&Navigate, app));
        assert_eq!(window.context_stack().len(), 1);
    })
    .unwrap();
}

#[test]
fn empty_dispatch_tree_refuses_navigation_and_replay_without_losing_global_quit() {
    let mut cx = TestAppContext::single();
    let navigations = Rc::new(Cell::new(0));
    let view_quits = Rc::new(Cell::new(0));
    let app_quits = Rc::new(Cell::new(0));
    cx.update({
        let app_quits = app_quits.clone();
        move |app| app.on_action::<Quit>(move |_, _| app_quits.set(app_quits.get() + 1))
    });
    let handle = cx.add_window({
        let navigations = navigations.clone();
        let view_quits = view_quits.clone();
        move |window, cx| {
            let focus = cx.focus_handle();
            window.focus(&focus);
            window
                .allow_contour_pending_action(Keystroke::parse("cmd-q").unwrap(), Quit)
                .unwrap();
            StartupCandidate {
                focus,
                navigations,
                view_quits,
            }
        }
    });
    cx.update_window(*handle, |_, window, app| {
        window.rendered_frame.dispatch_tree.clear();
        assert!(!window.input_frame_ready());
        assert!(window.context_stack().is_empty());
        assert!(!window.is_action_available(&Navigate, app));
        window.replay_pending_input(
            smallvec::smallvec![Replay {
                keystroke: Keystroke::parse("cmd-n").unwrap(),
                input_count: 1,
                bindings: smallvec::smallvec![KeyBinding::new("cmd-n", Navigate, None)],
            }],
            &[None],
            app,
        );
        window.dispatch_action(Box::new(Navigate), app);
        assert!(window.dispatch_keystroke(Keystroke::parse("cmd-q").unwrap(), app));
    })
    .unwrap();
    assert_eq!(navigations.get(), 0);
    assert_eq!(view_quits.get(), 0);
    assert_eq!(app_quits.get(), 1);
    cx.update(|app| {
        assert!(app.is_action_available(&Quit));
        assert!(!app.is_action_available(&Navigate));
        app.dispatch_action(&Quit);
    });
    assert_eq!(app_quits.get(), 2);
    cx.update_window(*handle, |_, window, app| {
        window.refresh();
        window.draw(app).clear();
        assert!(window.input_frame_ready());
        assert!(window.is_action_available(&Navigate, app));
        window.dispatch_action(Box::new(Navigate), app);
    })
    .unwrap();
    assert_eq!(navigations.get(), 1);
    assert_eq!(app_quits.get(), 2);
}

#[derive(Default)]
struct TextState {
    value: String,
    marked: Option<Range<usize>>,
    geometry_queries: usize,
}
struct Handler(Rc<RefCell<TextState>>);
impl InputHandler for Handler {
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut App,
    ) -> Option<UTF16Selection> {
        let end = self.0.borrow().value.encode_utf16().count();
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }
    fn marked_text_range(&mut self, _: &mut Window, _: &mut App) -> Option<Range<usize>> {
        self.0.borrow().marked.clone()
    }
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<String> {
        Some(self.0.borrow().value.clone())
    }
    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        _: &mut App,
    ) {
        self.0.borrow_mut().value.push_str(text);
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) {
        let mut state = self.0.borrow_mut();
        state.value.push_str(text);
        state.marked = Some(0..text.encode_utf16().count());
    }
    fn unmark_text(&mut self, _: &mut Window, _: &mut App) {
        self.0.borrow_mut().marked = None;
    }
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<Bounds<Pixels>> {
        self.0.borrow_mut().geometry_queries += 1;
        Some(Bounds::new(point(px(0.), px(0.)), size(px(10.), px(10.))))
    }
    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<usize> {
        self.0.borrow_mut().geometry_queries += 1;
        Some(0)
    }
}

struct Candidate {
    focus: FocusHandle,
    clipped: Rc<Cell<bool>>,
    old: Rc<RefCell<TextState>>,
    proposed: Rc<RefCell<TextState>>,
    view_quit: Rc<Cell<usize>>,
}
impl Render for Candidate {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let clipped = self.clipped.get();
        let focus = self.focus.clone();
        let target = if clipped {
            self.proposed.clone()
        } else {
            self.old.clone()
        };
        let view_quit = self.view_quit.clone();
        div().track_focus(&self.focus).size_full().child(
            canvas(
                move |bounds, window, _| {
                    let contour = clipped.then(|| {
                        PaintContour::from_polygon(vec![
                            bounds.origin,
                            bounds.origin + point(bounds.size.width, px(0.)),
                            bounds.origin + point(px(0.), bounds.size.height),
                        ])
                        .unwrap()
                    });
                    if let Some(contour) = &contour {
                        window
                            .with_contour_prepaint_clip(contour, |window| {
                                window.insert_hitbox(bounds, HitboxBehavior::Normal);
                            })
                            .unwrap();
                    } else {
                        window.insert_hitbox(bounds, HitboxBehavior::Normal);
                    }
                    contour
                },
                move |bounds, contour, window, cx| {
                    window.on_action(TypeId::of::<Quit>(), move |_, phase, _, cx| {
                        if phase == DispatchPhase::Bubble {
                            view_quit.set(view_quit.get() + 1);
                            cx.propagate();
                        }
                    });
                    if let Some(contour) = contour {
                        // A pending mask leaves the scene pending. This fixture
                        // deliberately inspects Window's real refusal path.
                        let _ = window.with_contour_clip(&contour, |window| {
                            window.handle_input(&focus, Handler(target), cx);
                            window.paint_quad(fill(bounds, Hsla::black()));
                        });
                    } else {
                        window.handle_input(&focus, Handler(target), cx);
                    }
                },
            )
            .size_full(),
        )
    }
}

#[test]
fn contour_pending_frame_retains_native_text_owner_and_refuses_new_dispatch() {
    let mut cx = TestAppContext::single();
    let clipped = Rc::new(Cell::new(false));
    let old = Rc::new(RefCell::new(TextState::default()));
    let proposed = Rc::new(RefCell::new(TextState::default()));
    let view_quit = Rc::new(Cell::new(0));
    let app_quit = Rc::new(Cell::new(0));
    let navigation = Rc::new(Cell::new(0));
    let window = cx.add_window({
        let clipped = clipped.clone();
        let old = old.clone();
        let proposed = proposed.clone();
        let view_quit = view_quit.clone();
        move |window, cx| {
            let focus = cx.focus_handle();
            window.focus(&focus);
            Candidate {
                focus,
                clipped,
                old,
                proposed,
                view_quit,
            }
        }
    });
    // TestPlatform's default maximized display exceeds the deliberate 4 MiB
    // single-mask budget. Exercise a real bounded card-sized viewport instead.
    cx.test_window(*window)
        .simulate_resize(size(px(320.), px(240.)));
    cx.update({
        let app_quit = app_quit.clone();
        let navigation = navigation.clone();
        move |app| {
            app.on_action::<Quit>(move |_, _| app_quit.set(app_quit.get() + 1));
            app.on_action::<Navigate>(move |_, _| navigation.set(navigation.get() + 1));
        }
    });
    let gate = Arc::new(Barrier::new(2));
    let worker = crate::contour::MaskWorker::new().unwrap();
    worker.hold_work_for_test(gate.clone());
    cx.update_window(*window, |_, window, app| {
        window.draw(app).clear();
        assert_eq!(
            window.contour_preparation_status(),
            crate::ContourPreparationStatus::Ready
        );
        assert!(
            window
                .platform_window
                .take_input_handler()
                .map(|handler| {
                    window.platform_window.set_input_handler(handler);
                })
                .is_some()
        );
        let old_hitbox = window.rendered_frame.hitboxes[0].id;
        window
            .rendered_frame
            .scene
            .use_contour_worker(worker.clone());
        window.next_frame.scene.use_contour_worker(worker.clone());
        window.contour_background = true;
        window
            .allow_contour_pending_action(Keystroke::parse("cmd-q").unwrap(), Quit)
            .unwrap();
        clipped.set(true);
        window.refresh();
        window.draw(app).clear();
        assert_eq!(
            window.contour_preparation_status(),
            crate::ContourPreparationStatus::Pending
        );
        let pending_token = window
            .frame_custody
            .candidate()
            .expect("actual candidate draw token");
        assert!(!window.is_frame_activated(pending_token));
        assert_eq!(window.rendered_frame.hitboxes[0].id, old_hitbox);
        assert!(window.rendered_frame.hitboxes[0].contour.is_none());
        assert!(!window.needs_present.get());
        assert!(window.next_frame.hitboxes.is_empty());
        assert!(window.dispatch_keystroke(Keystroke::parse("x").unwrap(), app));
        window.dispatch_action(Box::new(Navigate), app);
        let mut handler = window.platform_window.take_input_handler().unwrap();
        assert!(handler.selected_bounds(window, app).is_none());
        window.platform_window.set_input_handler(handler);
    })
    .unwrap();
    assert_eq!(old.borrow().value, "x");
    assert!(proposed.borrow().value.is_empty());
    assert_eq!(navigation.get(), 0);
    assert_eq!(old.borrow().geometry_queries, 0);
    let mut handler = cx
        .update_window(*window, |_, window, _| {
            window.platform_window.take_input_handler().unwrap()
        })
        .unwrap();
    // Exercise the same native wrapper used for marked text, outside an App
    // update, retaining the old concrete owner rather than replaying input.
    handler.replace_and_mark_text_in_range(None, "é😀", Some(0..3));
    assert_eq!(old.borrow().value, "xé😀");
    assert_eq!(old.borrow().marked, Some(0..3));
    assert!(proposed.borrow().value.is_empty());
    assert!(
        handler
            .character_index_for_point(point(px(1.), px(1.)))
            .is_none()
    );
    assert_eq!(old.borrow().geometry_queries, 0);
    cx.update_window(*window, |_, window, app| {
        window.platform_window.set_input_handler(handler);
        assert!(window.dispatch_keystroke(Keystroke::parse("cmd-q").unwrap(), app));
        assert_eq!(window.contour_input_refusals().actions, 1);
    })
    .unwrap();
    assert_eq!(app_quit.get(), 1);
    assert_eq!(
        view_quit.get(),
        0,
        "pending lifecycle must never route through the old view"
    );
    // Release the exact queued contour, then activate its actual prepared scene.
    // Input/navigation is never replayed to this new proposed controller.
    gate.wait();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while worker.has_pending_for_test() {
        assert!(
            std::time::Instant::now() < deadline,
            "owned contour worker timed out"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    // Ready geometry does not authorize replacing a still-composing client.
    // Settle the actual retained native owner before adopting the candidate.
    let mut handler = cx
        .update_window(*window, |_, window, _| {
            window.platform_window.take_input_handler().unwrap()
        })
        .unwrap();
    handler.unmark_text();
    assert!(old.borrow().marked.is_none());
    assert_eq!(old.borrow().value, "xé😀");
    cx.update_window(*window, |_, window, _| {
        window.platform_window.set_input_handler(handler);
    })
    .unwrap();
    cx.update_window(*window, |_, window, app| {
        window.draw(app).clear();
        assert_eq!(
            window.contour_preparation_status(),
            crate::ContourPreparationStatus::Ready
        );
        assert!(
            window
                .rendered_frame
                .hitboxes
                .iter()
                .any(|hitbox| hitbox.contour.is_some())
        );
        assert!(window.dispatch_keystroke(Keystroke::parse("y").unwrap(), app));
    })
    .unwrap();
    assert_eq!(old.borrow().value, "xé😀");
    assert_eq!(proposed.borrow().value, "y");
    assert_eq!(navigation.get(), 0);
    let mut handler = cx
        .update_window(*window, |_, window, _| {
            window.platform_window.take_input_handler().unwrap()
        })
        .unwrap();
    // Actual Ready handler captured the painted triangle, not its rectangle.
    // A corner inside the rectangle but outside the contour never reaches the
    // controller's geometry method; the retained old owner stays untouched.
    assert_eq!(
        handler.character_index_for_point(point(px(1.), px(1.))),
        Some(0)
    );
    assert_eq!(proposed.borrow().geometry_queries, 1);
    assert!(
        handler
            .character_index_for_point(point(px(300.), px(220.)))
            .is_none()
    );
    assert!(
        handler
            .character_index_for_point(point(px(-1.), px(1.)))
            .is_none()
    );
    assert_eq!(proposed.borrow().geometry_queries, 1);
    assert_eq!(old.borrow().geometry_queries, 0);
}

#[test]
fn contour_hitboxes_reject_an_actual_concave_cutout_before_dispatch() {
    let mut cx = TestAppContext::single();
    let window = cx.add_window(|_, _| crate::Empty);
    cx.update_window(*window, |_, window, app| {
        window.invalidator.set_phase(DrawPhase::Prepaint);
        let contour = PaintContour::from_polygon(vec![
            point(px(0.), px(0.)),
            point(px(100.), px(0.)),
            point(px(100.), px(100.)),
            point(px(50.), px(100.)),
            point(px(50.), px(50.)),
            point(px(0.), px(50.)),
        ])
        .unwrap();
        let hit = window
            .with_contour_prepaint_clip(&contour, |window| {
                window.insert_hitbox(
                    Bounds::new(point(px(0.), px(0.)), size(px(100.), px(100.))),
                    HitboxBehavior::Normal,
                )
            })
            .unwrap();
        assert!(
            window
                .next_frame
                .hit_test(point(px(75.), px(75.)))
                .ids
                .contains(&hit.id)
        );
        assert!(
            window
                .next_frame
                .hit_test(point(px(25.), px(75.)))
                .ids
                .is_empty()
        );
        assert!(
            window
                .next_frame
                .hit_test(point(px(25.), px(25.)))
                .ids
                .contains(&hit.id)
        );
        window.next_frame.clear();
        window.invalidator.set_phase(DrawPhase::None);
        window.refresh();
        window.draw(app).clear();
    })
    .unwrap();
}
