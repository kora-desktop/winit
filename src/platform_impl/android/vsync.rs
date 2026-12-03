//! Paces `RedrawRequested` with `AChoreographer` frame callbacks, so frames start on the
//! display's vsync, once per refresh, instead of as soon as a redraw is asked for and then
//! waiting in `eglSwapBuffers` or `vkAcquireNextImageKHR` for a free buffer.
//!
//! The callbacks run on a thread of their own: the choreographer needs a looper, and the main
//! looper's poll in `android-activity` does not expect callbacks. `setprop debug.winit.vsync 0`
//! turns pacing off, for comparing.
use std::cell::Cell;
use std::ffi::{c_void, CStr};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use android_activity::AndroidAppWaker;
use ndk::looper::{ForeignLooper, ThreadLooper};

use super::SharedFlagSetter;
use crate::platform_impl::android_pacer::{Pacer, Vsync};

macro_rules! debug {
    ($($arg:tt)*) => {
        tracing::debug!(target: "winit::android::vsync", $($arg)*)
    };
}

type FrameCallback = unsafe extern "C" fn(i64, *mut c_void);
type GetInstance = unsafe extern "C" fn() -> *mut c_void;
type PostFrameCallback64 = unsafe extern "C" fn(*mut c_void, Option<FrameCallback>, *mut c_void);
type RegisterRefreshRateCallback =
    unsafe extern "C" fn(*mut c_void, Option<FrameCallback>, *mut c_void);

/// The choreographer functions, looked up at run time: `postFrameCallback64` needs API 29 and
/// the refresh rate callback API 30, and the app may run on older releases.
#[derive(Clone, Copy)]
struct Functions {
    get_instance: GetInstance,
    post_frame_callback: PostFrameCallback64,
    register_refresh_rate_callback: Option<RegisterRefreshRateCallback>,
}

impl Functions {
    fn load() -> Option<Self> {
        unsafe {
            let library = libc::dlopen(c"libandroid.so".as_ptr(), libc::RTLD_NOW);
            if library.is_null() {
                return None;
            }
            let symbol = |name: &CStr| {
                let symbol = libc::dlsym(library, name.as_ptr());
                (!symbol.is_null()).then_some(symbol)
            };
            Some(Self {
                get_instance: std::mem::transmute::<*mut c_void, GetInstance>(symbol(
                    c"AChoreographer_getInstance",
                )?),
                post_frame_callback: std::mem::transmute::<*mut c_void, PostFrameCallback64>(
                    symbol(c"AChoreographer_postFrameCallback64")?,
                ),
                register_refresh_rate_callback: symbol(
                    c"AChoreographer_registerRefreshRateCallback",
                )
                .map(|symbol| {
                    std::mem::transmute::<*mut c_void, RegisterRefreshRateCallback>(symbol)
                }),
            })
        }
    }
}

struct Shared {
    pacer: Pacer,
    exit: AtomicBool,
    redraw: SharedFlagSetter,
    main: AndroidAppWaker,
    /// The vsync of the redraw last let through, in `CLOCK_MONOTONIC` nanoseconds.
    last_vsync: AtomicI64,
    /// How long after its vsync each redraw began, in microseconds, for the log.
    lags: Mutex<Vec<u32>>,
}

/// Asks for redraws on the next vsync, from any thread.
#[derive(Clone)]
pub(crate) struct VsyncHandle {
    shared: Arc<Shared>,
    looper: ForeignLooper,
}

impl VsyncHandle {
    /// Starts the vsync thread. `None` when the choreographer is missing (before API 29) or
    /// pacing is turned off; redraws then run as soon as they are asked for.
    pub(crate) fn start(redraw: SharedFlagSetter, main: AndroidAppWaker) -> Option<Self> {
        if system_property(c"debug.winit.vsync").as_deref() == Some("0") {
            debug!("off (debug.winit.vsync is 0)");
            return None;
        }
        let functions = Functions::load()?;
        let shared = Arc::new(Shared {
            pacer: Pacer::new(),
            exit: AtomicBool::new(false),
            redraw,
            main,
            last_vsync: AtomicI64::new(0),
            lags: Mutex::new(Vec::new()),
        });
        let (sender, receiver) = mpsc::sync_channel(1);
        let thread_shared = shared.clone();
        std::thread::Builder::new()
            .name("winit-vsync".into())
            .spawn(move || run(functions, thread_shared, sender))
            .ok()?;
        let looper = receiver.recv().ok()??;
        Some(Self { shared, looper })
    }

    pub(crate) fn request(&self) {
        if self.shared.pacer.request() {
            self.looper.wake();
        }
    }

    /// Notes that a redraw begins now, for the log of how long after their vsync redraws begin.
    pub(crate) fn redraw_began(&self) {
        let vsync = self.shared.last_vsync.load(Ordering::Acquire);
        if vsync == 0 || !self.shared.pacer.running() {
            return;
        }
        let lag = (monotonic_nanos() - vsync).max(0) / 1000;
        let mut lags = self.shared.lags.lock().unwrap();
        if lags.len() < 10_000 {
            lags.push(lag.min(u32::MAX as i64) as u32);
        }
    }

    pub(crate) fn stop(&self) {
        self.shared.exit.store(true, Ordering::Release);
        self.looper.wake();
    }
}

/// State of the vsync thread, shared with the callbacks it receives.
struct Context {
    functions: Functions,
    choreographer: *mut c_void,
    shared: Arc<Shared>,
    posted: Cell<bool>,
    /// The first vsync of the current run, and how many vsyncs and redraws it had.
    run: Cell<Option<(i64, u32, u32)>>,
    last: Cell<i64>,
    period: Cell<i64>,
}

fn run(functions: Functions, shared: Arc<Shared>, sender: mpsc::SyncSender<Option<ForeignLooper>>) {
    let looper = ThreadLooper::prepare();
    let choreographer = unsafe { (functions.get_instance)() };
    if choreographer.is_null() {
        let _ = sender.send(None);
        return;
    }
    let context = Box::new(Context {
        functions,
        choreographer,
        shared,
        posted: Cell::new(false),
        run: Cell::new(None),
        last: Cell::new(0),
        period: Cell::new(0),
    });
    let data = &*context as *const Context as *mut c_void;
    if let Some(register) = functions.register_refresh_rate_callback {
        unsafe { register(choreographer, Some(on_refresh_rate), data) };
    }
    let _ = sender.send(Some(looper.as_foreign().clone()));

    while !context.shared.exit.load(Ordering::Acquire) {
        context.post_if_running();
        if looper.poll_once().is_err() {
            break;
        }
    }
    debug!("stopped");
    // The choreographer belongs to this thread, so no callback can use `context` after it ends.
    drop(context);
}

impl Context {
    fn post_if_running(&self) {
        if self.shared.pacer.running() && !self.posted.get() {
            self.posted.set(true);
            let data = self as *const Context as *mut c_void;
            unsafe {
                (self.functions.post_frame_callback)(self.choreographer, Some(on_frame), data)
            };
        }
    }

    fn vsync(&self, at: i64) {
        self.posted.set(false);
        let (first, vsyncs, redraws) = self.run.get().unwrap_or((at, 0, 0));
        match self.shared.pacer.on_vsync() {
            Vsync::Draw => {
                self.run.set(Some((first, vsyncs + 1, redraws + 1)));
                self.last.set(at);
                self.shared.last_vsync.store(at, Ordering::Release);
                self.shared.redraw.set();
                self.shared.main.wake();
            },
            Vsync::Rest => {
                self.run.set(None);
                self.log_run(first, vsyncs, redraws);
            },
        }
        if !self.shared.exit.load(Ordering::Acquire) {
            self.post_if_running();
        }
    }

    fn log_run(&self, first: i64, vsyncs: u32, redraws: u32) {
        let mut lags = std::mem::take(&mut *self.shared.lags.lock().unwrap());
        if redraws == 0 {
            return;
        }
        lags.sort_unstable();
        let (median, longest) = match (lags.get(lags.len() / 2), lags.last()) {
            (Some(&median), Some(&longest)) => (median as f64 / 1000.0, longest as f64 / 1000.0),
            _ => (0.0, 0.0),
        };
        // The vsync that found nothing to draw ends the run and does not count.
        let seconds = (self.last.get() - first) as f64 / 1e9;
        debug!(
            "paused after {vsyncs} vsyncs in {seconds:.3} s, {redraws} redraws; redraws began a \
             median {median:.2} ms, at most {longest:.2} ms after their vsync"
        );
    }

    fn refresh_rate(&self, period: i64) {
        if period > 0 && period != self.period.replace(period) {
            debug!(
                "display refresh period {:.2} ms ({:.1} Hz)",
                period as f64 / 1e6,
                1e9 / period as f64
            );
        }
    }
}

unsafe extern "C" fn on_frame(frame_time_nanos: i64, data: *mut c_void) {
    let context = unsafe { &*(data as *const Context) };
    context.vsync(frame_time_nanos);
}

unsafe extern "C" fn on_refresh_rate(period_nanos: i64, data: *mut c_void) {
    let context = unsafe { &*(data as *const Context) };
    context.refresh_rate(period_nanos);
}

/// The clock of the choreographer's frame times.
fn monotonic_nanos() -> i64 {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    // `time_t` is 32 bits on armv7.
    #[allow(clippy::unnecessary_cast)]
    let nanos = now.tv_sec as i64 * 1_000_000_000 + now.tv_nsec as i64;
    nanos
}

fn system_property(name: &CStr) -> Option<String> {
    let mut value = [0u8; libc::PROP_VALUE_MAX as usize];
    let len = unsafe { libc::__system_property_get(name.as_ptr(), value.as_mut_ptr().cast()) };
    (len > 0).then(|| String::from_utf8_lossy(&value[..len as usize]).into_owned())
}
