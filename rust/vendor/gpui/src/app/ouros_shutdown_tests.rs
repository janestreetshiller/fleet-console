//! Deadline policy fixtures use TestPlatform; they do not close native windows.
use super::*;
use std::{cell::Cell, rc::Rc};

#[test]
fn shutdown_deadline_default_is_preserved_and_invalid_changes_do_not_mutate_it() {
    let cx = TestAppContext::single();
    cx.update(|app| {
        assert_eq!(app.shutdown_timeout, Duration::from_millis(100));
        assert!(app.set_shutdown_timeout(Duration::ZERO).is_err());
        assert_eq!(app.shutdown_timeout, Duration::from_millis(100));
        assert!(
            app.set_shutdown_timeout(Duration::from_secs(30) + Duration::from_nanos(1))
                .is_err()
        );
        assert_eq!(app.shutdown_timeout, Duration::from_millis(100));
    });
}
#[test]
fn shutdown_deadline_accepts_only_the_documented_positive_bounded_interval() {
    let cx = TestAppContext::single();
    cx.update(|app| {
        for timeout in [
            Duration::from_nanos(1),
            Duration::from_secs(10),
            Duration::from_secs(30),
        ] {
            app.set_shutdown_timeout(timeout).unwrap();
            assert_eq!(app.shutdown_timeout, timeout);
        }
    });
}
#[test]
fn quit_observer_cannot_change_deadline_after_shutdown_entry() {
    let cx = TestAppContext::single();
    let observed = Rc::new(Cell::new(false));
    let seen = observed.clone();
    cx.update(move |app| {
        app.set_shutdown_timeout(Duration::from_secs(10)).unwrap();
        app.on_app_quit(move |app| {
            assert!(app.shutdown_started);
            assert!(
                !app.quitting,
                "observer retains the existing pre-window-drop timing"
            );
            assert!(app.set_shutdown_timeout(Duration::from_secs(30)).is_err());
            assert_eq!(app.shutdown_timeout, Duration::from_secs(10));
            seen.set(true);
            futures::future::ready(())
        })
        .detach();
    });
    cx.update(|app| app.shutdown());
    assert!(observed.get(), "actual registered quit observer must run");
}
