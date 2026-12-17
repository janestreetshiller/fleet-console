//! Actual TestPlatform frame/EntityInputHandler custody. These fixtures do not
//! operate an OS input method or certify native runtime composition behavior.
use super::*;
use crate::{ElementInputHandler, EntityInputHandler, TestAppContext, UTF16Selection, canvas, div};

#[derive(Default)]
struct Client {
    text: String,
    marked: Option<Range<usize>>,
    commits: usize,
}
impl EntityInputHandler for Client {
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end = self.text.encode_utf16().count();
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }
    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.clone()
    }
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        Some(self.text.clone())
    }
    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.text.push_str(text);
        self.marked = None;
        cx.notify();
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.text = text.to_owned();
        self.marked = Some(0..text.encode_utf16().count());
        cx.notify();
    }
    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked.take().is_some() {
            self.commits += 1;
            cx.notify();
        }
    }
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }
    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        Some(0)
    }
}

struct Candidate {
    focus: FocusHandle,
    choice: Rc<Cell<u8>>,
    old: Entity<Client>,
    proposed: Entity<Client>,
}
impl Render for Candidate {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let focus = self.focus.clone();
        let target = match self.choice.get() {
            0 => Some(self.old.clone()),
            1 => Some(self.proposed.clone()),
            _ => None,
        };
        div().track_focus(&self.focus).size_full().child(
            canvas(
                |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
                move |bounds, _, window, cx| {
                    if let Some(target) = target.clone() {
                        window.handle_input(&focus, ElementInputHandler::new(bounds, target), cx);
                    }
                },
            )
            .size_full(),
        )
    }
}

struct Fixture {
    cx: TestAppContext,
    window: WindowHandle<Candidate>,
    choice: Rc<Cell<u8>>,
    old: Entity<Client>,
    proposed: Entity<Client>,
}
impl Fixture {
    fn new() -> Self {
        let mut cx = TestAppContext::single();
        let choice = Rc::new(Cell::new(0));
        let old = cx.new(|_| Client {
            text: "é😀かな".into(),
            marked: Some(0..5),
            commits: 0,
        });
        let proposed = cx.new(|_| Client::default());
        let window = cx.add_window({
            let choice = choice.clone();
            let old = old.clone();
            let proposed = proposed.clone();
            move |window, cx| {
                let focus = cx.focus_handle();
                window.focus(&focus);
                Candidate {
                    focus,
                    choice,
                    old,
                    proposed,
                }
            }
        });
        cx.test_window(*window)
            .simulate_resize(size(px(320.), px(240.)));
        cx.update_window(*window, |_, window, cx| window.draw(cx).clear())
            .unwrap();
        Self {
            cx,
            window,
            choice,
            old,
            proposed,
        }
    }
    fn draw(&mut self) {
        self.cx
            .update_window(*self.window, |_, window, cx| {
                window.refresh();
                window.draw(cx).clear();
            })
            .unwrap();
    }
    fn value(&self, owner: &Entity<Client>) -> (String, Option<Range<usize>>, usize) {
        self.cx.read_entity(owner, |client, _| {
            (client.text.clone(), client.marked.clone(), client.commits)
        })
    }
    fn native_unmark(&mut self) {
        let mut handler = self
            .cx
            .update_window(*self.window, |_, window, _| {
                window.platform_window.take_input_handler().unwrap()
            })
            .unwrap();
        handler.unmark_text();
        self.cx
            .update_window(*self.window, |_, window, _| {
                window.platform_window.set_input_handler(handler);
            })
            .unwrap();
    }
    fn configure_reset(
        &mut self,
    ) -> (
        oneshot::Sender<Result<(), String>>,
        Rc<RefCell<Vec<EntityId>>>,
    ) {
        let (send, receive) = oneshot::channel();
        let requested = Rc::new(RefCell::new(Vec::new()));
        let mut receive = Some(receive);
        self.cx
            .test_window(*self.window)
            .0
            .lock()
            .input_context_reset = Some(Box::new({
            let requested = requested.clone();
            move |owner| {
                requested.borrow_mut().push(owner);
                receive
                    .take()
                    .ok_or_else(|| anyhow!("reset requested twice"))
            }
        }));
        (send, requested)
    }
}

#[test]
fn same_entity_repaint_preserves_ime_without_reset_or_commit() {
    let mut fixture = Fixture::new();
    fixture.draw();
    assert_eq!(
        fixture.value(&fixture.old),
        ("é😀かな".into(), Some(0..5), 0)
    );
    fixture
        .cx
        .update_window(*fixture.window, |_, window, _| {
            assert!(window.input_frame_ready());
            assert_eq!(
                window
                    .platform_window
                    .take_input_handler()
                    .unwrap()
                    .input_owner(),
                Some(fixture.old.entity_id())
            );
        })
        .unwrap();
}

#[test]
fn different_entity_same_focus_defers_frame_until_real_native_unmark() {
    let mut fixture = Fixture::new();
    let old_hitbox = fixture
        .cx
        .update_window(*fixture.window, |_, window, _| {
            window.rendered_frame.hitboxes[0].id
        })
        .unwrap();
    fixture.choice.set(1);
    fixture.draw();
    fixture.cx.update_window(*fixture.window, |_, window, _| {
        assert!(!window.input_frame_ready());
        assert!(matches!(window.input_owner_change_status(), InputOwnerChangeStatus::WaitingForNativeUnmark { owner: Some(owner), proposed: Some(proposed), .. } if *owner == fixture.old.entity_id() && *proposed == fixture.proposed.entity_id()));
        assert_eq!(window.rendered_frame.hitboxes[0].id, old_hitbox);
        assert!(!window.needs_present.get());
        let handler = window.platform_window.take_input_handler().unwrap();
        assert_eq!(handler.input_owner(), Some(fixture.old.entity_id()));
        window.platform_window.set_input_handler(handler);
    }).unwrap();
    assert_eq!(
        fixture.value(&fixture.old),
        ("é😀かな".into(), Some(0..5), 0)
    );
    assert_eq!(fixture.value(&fixture.proposed), (String::new(), None, 0));
    fixture.native_unmark();
    fixture.draw();
    fixture
        .cx
        .update_window(*fixture.window, |_, window, cx| {
            assert!(window.input_frame_ready());
            assert!(window.dispatch_keystroke(Keystroke::parse("z").unwrap(), cx));
        })
        .unwrap();
    assert_eq!(fixture.value(&fixture.old), ("é😀かな".into(), None, 1));
    assert_eq!(fixture.value(&fixture.proposed).0, "z");
}

#[test]
fn reset_acknowledgment_preserves_old_draft_and_requires_fresh_frame() {
    let mut fixture = Fixture::new();
    let old_hitbox = fixture
        .cx
        .update_window(*fixture.window, |_, window, _| {
            window.rendered_frame.hitboxes[0].id
        })
        .unwrap();
    let (send, requested) = fixture.configure_reset();
    fixture.choice.set(1);
    fixture.draw();
    assert_eq!(requested.borrow().as_slice(), &[fixture.old.entity_id()]);
    assert_eq!(fixture.value(&fixture.old), ("é😀かな".into(), None, 1));
    let mut handler = fixture
        .cx
        .update_window(*fixture.window, |_, window, cx| {
            assert!(matches!(
                window.input_owner_change_status(),
                InputOwnerChangeStatus::Resetting { .. }
            ));
            assert!(!window.input_frame_ready());
            // A plain keystroke cannot reach either field while reset is pending.
            window.dispatch_keystroke(Keystroke::parse("x").unwrap(), cx);
            window.platform_window.take_input_handler().unwrap()
        })
        .unwrap();
    // Late native composition is refused, never attached to a new entity.
    handler.replace_and_mark_text_in_range(None, "late😀", None);
    fixture
        .cx
        .update_window(*fixture.window, |_, window, _| {
            window.platform_window.set_input_handler(handler)
        })
        .unwrap();
    assert_eq!(fixture.value(&fixture.old), ("é😀かな".into(), None, 1));
    assert_eq!(fixture.value(&fixture.proposed), (String::new(), None, 0));
    send.send(Ok(())).unwrap();
    fixture
        .cx
        .update_window(*fixture.window, |_, window, _| {
            // Sending the acknowledgment alone cannot activate the new client.
            assert!(matches!(
                window.input_owner_change_status(),
                InputOwnerChangeStatus::Resetting { .. }
            ));
            assert!(!window.input_frame_ready());
            assert_eq!(window.rendered_frame.hitboxes[0].id, old_hitbox);
        })
        .unwrap();
    fixture.cx.run_until_parked();
    fixture
        .cx
        .update_window(*fixture.window, |_, window, cx| {
            assert!(window.input_frame_ready());
            assert_ne!(window.rendered_frame.hitboxes[0].id, old_hitbox);
            let handler = window.platform_window.take_input_handler().unwrap();
            assert_eq!(handler.input_owner(), Some(fixture.proposed.entity_id()));
            window.platform_window.set_input_handler(handler);
            assert!(window.dispatch_keystroke(Keystroke::parse("y").unwrap(), cx));
        })
        .unwrap();
    assert_eq!(fixture.value(&fixture.old), ("é😀かな".into(), None, 1));
    assert_eq!(fixture.value(&fixture.proposed).0, "y");
}

#[test]
fn failed_native_reset_cannot_adopt_or_route_input_to_proposed_owner() {
    let mut fixture = Fixture::new();
    let (send, _) = fixture.configure_reset();
    fixture.choice.set(1);
    fixture.draw();
    send.send(Err("native reset fixture refused".into()))
        .unwrap();
    fixture.cx.run_until_parked();
    fixture.draw();
    fixture.cx.update_window(*fixture.window, |_, window, cx| {
        assert!(matches!(window.input_owner_change_status(), InputOwnerChangeStatus::Failed { reason, .. } if reason == "native reset fixture refused"));
        assert!(!window.input_frame_ready());
        window.dispatch_keystroke(Keystroke::parse("x").unwrap(), cx);
    }).unwrap();
    assert_eq!(fixture.value(&fixture.old), ("é😀かな".into(), None, 1));
    assert_eq!(fixture.value(&fixture.proposed), (String::new(), None, 0));
}

#[test]
fn removing_input_owner_waits_for_native_composition_without_erasing_text() {
    let mut fixture = Fixture::new();
    fixture.choice.set(2);
    fixture.draw();
    fixture
        .cx
        .update_window(*fixture.window, |_, window, _| {
            assert!(matches!(
                window.input_owner_change_status(),
                InputOwnerChangeStatus::WaitingForNativeUnmark { proposed: None, .. }
            ));
            assert!(!window.input_frame_ready());
        })
        .unwrap();
    assert_eq!(
        fixture.value(&fixture.old),
        ("é😀かな".into(), Some(0..5), 0)
    );
    fixture.native_unmark();
    fixture.draw();
    fixture
        .cx
        .update_window(*fixture.window, |_, window, _| {
            assert!(window.input_frame_ready());
            assert!(window.platform_window.take_input_handler().is_none());
        })
        .unwrap();
    assert_eq!(fixture.value(&fixture.old), ("é😀かな".into(), None, 1));
}
