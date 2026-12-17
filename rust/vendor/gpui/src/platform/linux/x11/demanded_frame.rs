//! One-shot main-thread frame demand, independent of X11 for regression tests.
use std::{cell::Cell, rc::{Rc, Weak}};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Delivery {
    Complete,
    Retry,
}

struct Demand<T> {
    owner: Weak<T>,
    queued: Cell<bool>,
    enqueue: Box<dyn Fn(Box<dyn FnOnce()>)>,
    deliver: Box<dyn Fn(Rc<T>) -> Delivery>,
}

impl<T: 'static> Demand<T> {
    fn schedule(self: &Rc<Self>) {
        // Neither requesting a frame nor queuing it borrows window state.
        if self.owner.strong_count() == 0 || self.queued.replace(true) {
            return;
        }
        let demand = self.clone();
        (self.enqueue)(Box::new(move || {
            // Invalidation during the callback must get its own later turn.
            demand.queued.set(false);
            if let Some(owner) = demand.owner.upgrade()
                && (demand.deliver)(owner) == Delivery::Retry
            {
                demand.schedule();
            }
        }));
    }
}

/// `enqueue` must defer onto the main thread and pace subsequent turns. Jobs
/// retain only weak window custody; a transient reentrant borrow retries rather
/// than losing demand. A completed delivery never schedules idle work.
pub(super) fn frame_waker<T: 'static>(
    owner: Weak<T>,
    enqueue: impl Fn(Box<dyn FnOnce()>) + 'static,
    deliver: impl Fn(Rc<T>) -> Delivery + 'static,
) -> Rc<dyn Fn()> {
    let demand = Rc::new(Demand {
        owner,
        queued: Cell::new(false),
        enqueue: Box::new(enqueue),
        deliver: Box::new(deliver),
    });
    Rc::new(move || demand.schedule())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, collections::VecDeque};

    type Queue = Rc<RefCell<VecDeque<Box<dyn FnOnce()>>>>;

    struct Window {
        open: Cell<bool>,
        generation: RefCell<usize>,
    }

    fn window() -> Rc<Window> {
        Rc::new(Window { open: Cell::new(true), generation: RefCell::new(1) })
    }

    fn enqueue(queue: &Queue) -> impl Fn(Box<dyn FnOnce()>) + 'static {
        let queue = queue.clone();
        move |job| queue.borrow_mut().push_back(job)
    }

    fn deliver(window: Rc<Window>) -> Delivery {
        if !window.open.get() { return Delivery::Complete; }
        let Ok(mut generation) = window.generation.try_borrow_mut() else {
            return Delivery::Retry;
        };
        *generation += 1;
        Delivery::Complete
    }

    fn turn(queue: &Queue) {
        let job = queue.borrow_mut().pop_front().expect("a demanded turn");
        job();
    }

    #[test]
    fn wake_while_borrowed_is_deferred_and_burst_coalesced() {
        let window = window();
        let queue = Queue::default();
        let wake = frame_waker(Rc::downgrade(&window), enqueue(&queue), deliver);
        let generation = window.generation.borrow_mut();
        for _ in 0..100 { wake(); }
        assert_eq!(*generation, 1);
        assert_eq!(queue.borrow().len(), 1);
        drop(generation);
        turn(&queue);
        assert_eq!(*window.generation.borrow(), 2);
        assert!(queue.borrow().is_empty(), "no idle repaint loop");
        wake();
        turn(&queue);
        assert_eq!(*window.generation.borrow(), 3);
        assert!(queue.borrow().is_empty());
    }

    #[test]
    fn reentrant_borrow_at_delivery_retries_without_losing_demand() {
        let window = window();
        let queue = Queue::default();
        let wake = frame_waker(Rc::downgrade(&window), enqueue(&queue), deliver);
        wake();
        let generation = window.generation.borrow_mut();
        turn(&queue);
        assert_eq!(*generation, 1);
        assert_eq!(queue.borrow().len(), 1);
        wake();
        assert_eq!(queue.borrow().len(), 1);
        drop(generation);
        turn(&queue);
        assert_eq!(*window.generation.borrow(), 2);
        assert!(queue.borrow().is_empty());
    }

    #[test]
    fn close_with_retained_state_cancels_queued_and_future_frames() {
        let window = window();
        let queue = Queue::default();
        let wake = frame_waker(Rc::downgrade(&window), enqueue(&queue), deliver);
        wake();
        window.open.set(false);
        turn(&queue);
        wake();
        turn(&queue);
        assert_eq!(*window.generation.borrow(), 1);
        assert!(queue.borrow().is_empty());
    }

    #[test]
    fn queued_wake_does_not_keep_window_alive() {
        let window = window();
        let weak = Rc::downgrade(&window);
        let queue = Queue::default();
        let wake = frame_waker(weak.clone(), enqueue(&queue), deliver);
        wake();
        assert_eq!(Rc::strong_count(&window), 1);
        drop(window);
        assert!(weak.upgrade().is_none());
        turn(&queue);
        wake();
        assert!(queue.borrow().is_empty());
    }

    #[test]
    fn callback_invalidation_gets_a_later_turn_not_recursion() {
        let window = window();
        let queue = Queue::default();
        let slot = Rc::new(RefCell::new(None::<Rc<dyn Fn()>>));
        let wake = frame_waker(Rc::downgrade(&window), enqueue(&queue), {
            let slot = slot.clone();
            move |window| {
                let mut generation = window.generation.borrow_mut();
                *generation += 1;
                if *generation == 2 { slot.borrow().as_ref().unwrap()(); }
                Delivery::Complete
            }
        });
        *slot.borrow_mut() = Some(wake.clone());
        wake();
        turn(&queue);
        assert_eq!(*window.generation.borrow(), 2);
        assert_eq!(queue.borrow().len(), 1);
        turn(&queue);
        assert_eq!(*window.generation.borrow(), 3);
        assert!(queue.borrow().is_empty());
        slot.borrow_mut().take();
    }
}
