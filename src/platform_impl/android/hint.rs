//! Tells the system how long the app's threads take for each frame (`APerformanceHint`, API 33),
//! so it keeps the processor fast enough for them. Without it a phone draws a light frame at
//! close to its slowest clock, and the odd frame with more to do misses its refresh.

use std::ffi::{c_void, CStr};
use std::sync::Mutex;

type Manager = unsafe extern "C" fn() -> *mut c_void;
type Create = unsafe extern "C" fn(*mut c_void, *const i32, usize, i64) -> *mut c_void;
type Report = unsafe extern "C" fn(*mut c_void, i64) -> i32;
type Close = unsafe extern "C" fn(*mut c_void);

pub(crate) struct Hints {
    manager: *mut c_void,
    create: Create,
    report: Report,
    close: Close,
    target: i64,
    state: Mutex<State>,
}

// SAFETY: the performance hint API may be called from any thread; calls on one session are
// serialized by `state`.
unsafe impl Send for Hints {}
unsafe impl Sync for Hints {}

struct State {
    session: *mut c_void,
    /// The threads of the session: the one that draws, and the one that queues frames.
    threads: [i32; 2],
    drawing: i32,
    began: Option<i64>,
}

impl Hints {
    pub(crate) fn load(target: i64) -> Option<Self> {
        unsafe {
            let library = libc::dlopen(c"libandroid.so".as_ptr(), libc::RTLD_NOW);
            if library.is_null() {
                return None;
            }
            let symbol = |name: &CStr| {
                let symbol = libc::dlsym(library, name.as_ptr());
                (!symbol.is_null()).then_some(symbol)
            };
            let manager: Manager = std::mem::transmute(symbol(c"APerformanceHint_getManager")?);
            let manager = manager();
            if manager.is_null() {
                return None;
            }
            Some(Self {
                manager,
                create: std::mem::transmute::<*mut c_void, Create>(symbol(
                    c"APerformanceHint_createSession",
                )?),
                report: std::mem::transmute::<*mut c_void, Report>(symbol(
                    c"APerformanceHint_reportActualWorkDuration",
                )?),
                close: std::mem::transmute::<*mut c_void, Close>(symbol(
                    c"APerformanceHint_closeSession",
                )?),
                target,
                state: Mutex::new(State {
                    session: std::ptr::null_mut(),
                    threads: [0; 2],
                    drawing: 0,
                    began: None,
                }),
            })
        }
    }

    /// A redraw begins at `time`, on this thread.
    pub(crate) fn began(&self, time: i64) {
        let mut state = self.state.lock().unwrap();
        state.drawing = unsafe { libc::gettid() };
        state.began = Some(time);
    }

    /// The frame of the last redraw was queued at `time`, on this thread.
    pub(crate) fn queued(&self, time: i64) {
        let mut state = self.state.lock().unwrap();
        let Some(began) = state.began.take() else { return };
        let threads = [state.drawing, unsafe { libc::gettid() }];
        if threads != state.threads {
            if !state.session.is_null() {
                unsafe { (self.close)(state.session) };
            }
            let count = if threads[0] == threads[1] { 1 } else { 2 };
            state.session =
                unsafe { (self.create)(self.manager, threads.as_ptr(), count, self.target) };
            state.threads = threads;
            tracing::info!(
                "performance hints for threads {threads:?}, target {} us: {}",
                self.target / 1000,
                if state.session.is_null() { "refused" } else { "on" }
            );
        }
        if !state.session.is_null() && time > began {
            unsafe { (self.report)(state.session, time - began) };
        }
    }
}

impl Drop for Hints {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap();
        if !state.session.is_null() {
            unsafe { (self.close)(state.session) };
        }
    }
}
