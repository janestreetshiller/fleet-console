// Runs the production X11 scheduler without an X server or GPUI/GPU linkage:
// rustc --edition=2024 --test tests/x11_demand.rs -o <ignored-output>
#[path = "../src/platform/linux/x11/demanded_frame.rs"]
mod demanded_frame;
