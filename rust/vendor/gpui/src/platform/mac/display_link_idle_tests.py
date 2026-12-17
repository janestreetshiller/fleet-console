#!/usr/bin/env python3
"""Focused executable tests of the macOS display-link lifecycle source.

Run on the native build host under its shared build lease:
  python3 vendor/gpui/src/platform/mac/display_link_idle_tests.py --output <scratch-dir>

Compiles the unmodified production method bodies using rustc --test. Only the
AppKit/CoreVideo/libdispatch boundary and unrelated window fields are substituted;
this does not prove native rendering, timing, or installed-app acceptance. Output
retains the exact generated Rust and source hashes for independent review.
"""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess


def item(source, signature):
    """Extract one complete current Rust item; reject missing/ambiguous anchors."""
    assert source.count(signature) == 1, signature
    start = source.index(signature)
    opening = source.index("{", start)
    depth = 1
    end = opening + 1
    while depth:
        depth += (source[end] == "{") - (source[end] == "}")
        end += 1
    return source[start:end]


BOUNDARY = r'''
#![allow(dead_code, non_snake_case, non_camel_case_types, non_upper_case_globals)]
use std::{cell::Cell, ffi::c_void, rc::Rc, sync::{Arc, Weak}};
type Result<T> = std::result::Result<T, &'static str>;
trait ResultExt<T> { fn log_err(self) -> Option<T>; }
impl<T> ResultExt<T> for Result<T> { fn log_err(self) -> Option<T> { self.ok() } }
struct Mutex<T>(std::sync::Mutex<T>);
impl<T> Mutex<T> {
    fn new(value: T) -> Self { Self(std::sync::Mutex::new(value)) }
    fn lock(&self) -> std::sync::MutexGuard<'_, T> { self.0.lock().unwrap() }
    fn try_lock(&self) -> Option<std::sync::MutexGuard<'_, T>> { self.0.try_lock().ok() }
}
#[derive(Default)]
struct Dispatch { depth: Cell<i32>, resumes: Cell<u32>, suspends: Cell<u32> }
mod dispatch_sys {
    pub struct dispatch_object_t { pub _ds: *const super::Dispatch }
}
unsafe fn dispatch_resume(object: dispatch_sys::dispatch_object_t) {
    let d = unsafe { &*object._ds };
    assert_eq!(d.depth.get(), 1, "unbalanced dispatch resume");
    d.depth.set(0); d.resumes.set(d.resumes.get() + 1);
}
unsafe fn dispatch_suspend(object: dispatch_sys::dispatch_object_t) {
    let d = unsafe { &*object._ds };
    assert_eq!(d.depth.get(), 0, "unbalanced dispatch suspend");
    d.depth.set(1); d.suspends.set(d.suspends.get() + 1);
}
#[derive(Default)]
struct NativeLink { starts: u32, stops: u32, failures_left: u32 }
impl NativeLink {
    unsafe fn start(&mut self) -> Result<()> {
        self.starts += 1;
        if self.failures_left > 0 { self.failures_left -= 1; Err("injected CVDisplayLinkStart failure") }
        else { Ok(()) }
    }
    unsafe fn stop(&mut self) -> Result<()> { self.stops += 1; Ok(()) }
}
struct DisplayLink {
    display_link: Option<NativeLink>,
    frame_requests: *const Dispatch,
    running: bool,
    _dispatch_owner: Box<Dispatch>,
}
impl DisplayLink {
    fn new(_: u32, _: *mut c_void, _: unsafe extern "C" fn(*mut c_void)) -> Result<Self> {
        let d = Box::new(Dispatch { depth: Cell::new(1), ..Default::default() });
        Ok(Self { display_link: Some(NativeLink::default()), frame_requests: &*d,
            running: false, _dispatch_owner: d })
    }
}
#[derive(Clone, Copy)]
struct NSWindowOcclusionState(bool);
impl NSWindowOcclusionState {
    const NSWindowOcclusionStateVisible: Self = Self(true);
    fn contains(self, other: Self) -> bool { self.0 && other.0 }
}
struct NativeWindow { visible: bool, display: u32 }
impl NativeWindow {
    unsafe fn occlusionState(&self) -> NSWindowOcclusionState { NSWindowOcclusionState(self.visible) }
    unsafe fn screen(&self) -> u32 { self.display }
}
unsafe fn display_id_for_screen(screen: u32) -> u32 { screen }
struct View(*mut Object);
impl View { fn as_ptr(&self) -> *mut Object { self.0 } }
struct Object(Weak<Mutex<MacWindowState>>);
type id = *mut Object;
unsafe fn get_window_state(view: &Object) -> Arc<Mutex<MacWindowState>> { view.0.upgrade().unwrap() }
#[derive(Default)]
struct RequestFrameOptions;
struct Scene;
#[derive(Default)]
struct Renderer { draws: u32 }
impl Renderer { fn draw(&mut self, _: &Scene) { self.draws += 1; } }
struct MacWindowState {
    idle_steps: u32,
    frame_drawn: bool,
    display_link: Option<DisplayLink>,
    display_link_display: Option<u32>,
    native_window: NativeWindow,
    native_view: View,
    request_frame_callback: Option<Box<dyn FnMut(RequestFrameOptions)>>,
    renderer: Renderer,
}
struct MacWindow(Arc<Mutex<MacWindowState>>);
fn fixture(visible: bool) -> (MacWindow, Box<Object>) {
    let state = Arc::new(Mutex::new(MacWindowState {
        idle_steps: 0, frame_drawn: false, display_link: None, display_link_display: None,
        native_window: NativeWindow { visible, display: 1 }, native_view: View(std::ptr::null_mut()),
        request_frame_callback: None, renderer: Renderer::default(),
    }));
    let mut view = Box::new(Object(Arc::downgrade(&state)));
    state.lock().native_view = View(&mut *view);
    (MacWindow(state), view)
}
'''

TESTS = r'''
#[test]
fn retained_frame_waker_does_not_retain_window() {
    let (window, _view) = fixture(true);
    let weak = Arc::downgrade(&window.0);
    let waker = window.frame_waker().unwrap();
    // Production window.rs captures the invalidator (which owns this waker)
    // in the request-frame callback retained by MacWindowState.
    let callback_waker = waker.clone();
    window.0.lock().request_frame_callback = Some(Box::new(move |_| callback_waker()));
    drop(window);
    assert!(weak.upgrade().is_none(), "request-frame callback/waker retains closed window");
    waker(); // A stale invalidator wake after close is a safe no-op.
}
#[test]
fn failed_start_can_retry_with_balanced_dispatch() {
    let mut link = DisplayLink::new(1, std::ptr::null_mut(), step).unwrap();
    link.display_link.as_mut().unwrap().failures_left = 1;
    assert!(link.start().is_err());
    assert!(!link.running, "failed start falsely marked running");
    assert_eq!(link._dispatch_owner.depth.get(), 1);
    assert!(link.start().is_ok());
    assert!(link.running);
    assert_eq!(link.display_link.as_ref().unwrap().starts, 2);
    assert_eq!(link._dispatch_owner.depth.get(), 0);
    link.stop().unwrap();
    assert_eq!(link._dispatch_owner.depth.get(), 1);
}
#[test]
fn wake_keeps_occluded_window_stopped() {
    let (window, _view) = fixture(true);
    {
        let mut state = window.0.lock();
        state.start_display_link();
        state.native_window.visible = false;
        state.stop_display_link();
    }
    window.frame_waker().unwrap()();
    assert!(!window.0.lock().display_link.as_ref().unwrap().running,
        "invalidator restarted an occluded window");
}
#[test]
fn queued_native_step_does_not_deliver_occluded_ui_work() {
    let (window, mut view) = fixture(true);
    let calls = Rc::new(Cell::new(0));
    {
        let mut state = window.0.lock();
        let calls = calls.clone();
        state.request_frame_callback = Some(Box::new(move |_| calls.set(calls.get() + 1)));
        state.start_display_link();
        state.native_window.visible = false;
    }
    unsafe { step((&mut *view as *mut Object).cast()); }
    assert_eq!(calls.get(), 0, "queued display step ran occluded visual work");
    assert!(!window.0.lock().display_link.as_ref().unwrap().running);
}
#[test]
fn wake_rebinds_changed_display() {
    let (window, _view) = fixture(true);
    {
        let mut state = window.0.lock();
        state.start_display_link();
        state.stop_display_link();
        state.native_window.display = 2;
    }
    window.frame_waker().unwrap()();
    let state = window.0.lock();
    assert_eq!(state.display_link_display, Some(2));
    assert!(state.display_link.as_ref().unwrap().running);
}
#[test]
fn repeated_start_and_stop_are_idempotent() {
    let mut link = DisplayLink::new(1, std::ptr::null_mut(), step).unwrap();
    for _ in 0..4 {
        link.start().unwrap(); link.start().unwrap();
        link.stop().unwrap(); link.stop().unwrap();
    }
    assert_eq!(link.display_link.as_ref().unwrap().starts, 4);
    assert_eq!(link.display_link.as_ref().unwrap().stops, 4);
    assert_eq!(link._dispatch_owner.depth.get(), 1);
}
'''


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, default=Path(__file__).resolve().parent)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--filter", default="")
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    window_path = args.source / "window.rs"
    link_path = args.source / "display_link.rs"
    window = window_path.read_text()
    link = link_path.read_text()
    chunks = [BOUNDARY, "impl DisplayLink {"]
    chunks += [item(link, f"    pub fn {name}(&mut self) -> Result<()> {{") for name in ("start", "stop")]
    chunks += ["}", "impl MacWindowState {"]
    chunks += [item(window, f"    fn {name}(&mut self) {{") for name in (
        "start_display_link", "stop_display_link", "resume_display_link")]
    chunks += ["}", "impl MacWindow {", item(window, "    fn frame_waker(&self) -> Option<Rc<dyn Fn()>> {"),
               item(window, "    fn draw(&self, scene: &crate::Scene) {"), "}"]
    constant = next(line for line in window.splitlines() if line.startswith("const IDLE_STEPS_BEFORE_REST:"))
    chunks += [constant, item(window, 'unsafe extern "C" fn step(view: *mut c_void) {'), TESTS]
    generated = args.output / "display_link_idle_harness.rs"
    generated.write_text("\n".join(chunks))
    hashes = {str(path.resolve()): hashlib.sha256(path.read_bytes()).hexdigest()
              for path in (window_path, link_path, Path(__file__), generated)}
    (args.output / "source-hashes.json").write_text(json.dumps(hashes, indent=2) + "\n")
    executable = args.output / "display_link_idle_tests"
    subprocess.run(["rustc", "--edition=2024", "--test", str(generated), "-o", str(executable)], check=True)
    completed = subprocess.run([str(executable), args.filter, "--nocapture", "--test-threads=1"])
    raise SystemExit(completed.returncode)


if __name__ == "__main__":
    main()
