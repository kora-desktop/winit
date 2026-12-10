//! Marks for profiling builds: each vsync and what it found, each redraw asked for, each touch
//! UIKit hands the view with its position and age, and the display link pausing, in
//! Instruments' Points of Interest track (`frame-trace` feature). Without the feature they
//! compile to nothing.

/// Marks an instant whose name is built only while a trace records the app; an empty name
/// marks nothing.
#[cfg(feature = "frame-trace")]
pub(crate) fn mark_with(name: impl FnOnce() -> String) {
    use std::ffi::{c_char, CString};

    extern "C" {
        fn winit_signpost_enabled() -> bool;
        fn winit_signpost_event(name: *const c_char);
    }

    // SAFETY: a plain os_signpost check with no arguments.
    if !unsafe { winit_signpost_enabled() } {
        return;
    }
    let name = name();
    if name.is_empty() {
        return;
    }
    let name = CString::new(name.replace('\0', " ")).unwrap_or_default();
    // SAFETY: the name is a NUL-terminated copy that outlives the call.
    unsafe { winit_signpost_event(name.as_ptr()) }
}

#[cfg(not(feature = "frame-trace"))]
#[inline(always)]
pub(crate) fn mark_with(_name: impl FnOnce() -> String) {}
