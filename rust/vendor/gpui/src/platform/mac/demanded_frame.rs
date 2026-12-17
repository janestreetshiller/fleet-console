//! Main-thread demand scheduling, independent of AppKit for regression tests.
use std::{cell::Cell, rc::Rc, sync::{Arc, Weak}};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WakeAction { Ignore, ResumeVsync, DrawOnce }

pub(crate) fn wake_action(open: bool, visible: bool) -> WakeAction {
    if !open { WakeAction::Ignore } else if visible { WakeAction::ResumeVsync } else { WakeAction::DrawOnce }
}

/// Enqueue without acquiring window state: a wake may originate with that
/// state locked on the same thread. The queued job retains only weak custody.
pub(crate) fn frame_waker<T: 'static>(
    state: Weak<T>,
    enqueue: impl Fn(Box<dyn FnOnce()>) + 'static,
    deliver: impl Fn(Arc<T>) + 'static,
) -> Rc<dyn Fn()> {
    let pending = Rc::new(Cell::new(false));
    let deliver = Rc::new(deliver);
    Rc::new(move || {
        if pending.replace(true) { return; }
        let state = state.clone();
        let pending = pending.clone();
        let deliver = deliver.clone();
        enqueue(Box::new(move || {
            // A new invalidation during delivery may queue its next turn.
            pending.set(false);
            if let Some(state) = state.upgrade() { deliver(state); }
        }));
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, collections::VecDeque, sync::Mutex};
    type Queue = Rc<RefCell<VecDeque<Box<dyn FnOnce()>>>>;
    fn queued_waker(state: &Arc<Mutex<usize>>, queue: &Queue) -> Rc<dyn Fn()> {
        let queue = queue.clone();
        frame_waker(Arc::downgrade(state), move |job| queue.borrow_mut().push_back(job), |state| {
            *state.try_lock().expect("delivery must run after lock holder returns") += 1;
        })
    }
    fn drain(queue: &Queue) {
        loop {
            let job = queue.borrow_mut().pop_front();
            let Some(job) = job else { break };
            job();
        }
    }
    #[test]
    fn lock_held_wake_is_deferred_without_losing_demand() {
        let state = Arc::new(Mutex::new(0)); let queue = Queue::default();
        let wake = queued_waker(&state, &queue); let lock = state.lock().unwrap();
        wake(); assert_eq!(*lock, 0); drop(lock); drain(&queue);
        assert_eq!(*state.lock().unwrap(), 1);
    }
    #[test]
    fn burst_coalesces_and_idle_does_not_reschedule() {
        let state = Arc::new(Mutex::new(0)); let queue = Queue::default();
        let wake = queued_waker(&state, &queue);
        for _ in 0..100 { wake(); }
        assert_eq!(queue.borrow().len(), 1); drain(&queue);
        assert_eq!(*state.lock().unwrap(), 1); assert!(queue.borrow().is_empty());
        drain(&queue); assert_eq!(*state.lock().unwrap(), 1);
        wake(); drain(&queue); assert_eq!(*state.lock().unwrap(), 2);
    }
    #[test]
    fn queued_and_future_wakes_do_not_retain_dropped_window() {
        let state = Arc::new(Mutex::new(0)); let weak = Arc::downgrade(&state);
        let queue = Queue::default(); let wake = queued_waker(&state, &queue);
        wake(); assert_eq!(Arc::strong_count(&state), 1); drop(state);
        assert!(weak.upgrade().is_none()); drain(&queue); wake(); drain(&queue);
        assert!(queue.borrow().is_empty());
    }
    #[test]
    fn closed_owner_is_ignored_even_if_native_view_retains_state() {
        for visible in [false, true] { assert_eq!(wake_action(false, visible), WakeAction::Ignore); }
    }
    #[test]
    fn visible_demand_keeps_normal_vsync() { assert_eq!(wake_action(true, true), WakeAction::ResumeVsync); }
    #[test]
    fn retained_occluded_demand_draws_once() { assert_eq!(wake_action(true, false), WakeAction::DrawOnce); }
    #[test]
    fn new_demand_during_delivery_gets_a_subsequent_turn() {
        let state = Arc::new(Cell::new(0)); let queue = Queue::default();
        let slot = Rc::new(RefCell::new(None::<Rc<dyn Fn()>>));
        let wake = frame_waker(Arc::downgrade(&state), {
            let queue = queue.clone(); move |job| queue.borrow_mut().push_back(job)
        }, {
            let slot = slot.clone(); move |state| {
                state.set(state.get() + 1);
                if state.get() == 1 { slot.borrow().as_ref().unwrap()(); }
            }
        });
        *slot.borrow_mut() = Some(wake.clone()); wake(); drain(&queue);
        assert_eq!(state.get(), 2); assert!(queue.borrow().is_empty()); slot.borrow_mut().take();
    }
}