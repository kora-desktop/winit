//! Paces `RedrawRequested` with `AChoreographer` frame callbacks, so frames start on the
//! display's vsync, once per refresh, instead of as soon as a redraw is asked for and then
//! waiting in `eglSwapBuffers` or `vkAcquireNextImageKHR` for a free buffer.
//!
//! The callbacks run on a thread of their own: the choreographer needs a looper, and the main
//! looper's poll in `android-activity` does not expect callbacks. `setprop debug.winit.vsync 0`
//! turns pacing off, for comparing.
//!
//! A redraw asked for while nothing is drawn (the first after a rest, such as the first move of a
//! touch) runs at once instead of at the next vsync, which is up to a refresh away. It stands for
//! the next vsync's frame: that vsync draws nothing and the frames after it are paced again, so
//! the app still draws at most one frame per refresh. `setprop debug.winit.drawnow 0` waits for
//! the vsync instead, and `2` also draws on the next vsync, for comparing: that is a second frame
//! in one refresh, and where one frame takes well under a refresh (a 60 Hz display) both reach
//! the buffer queue before the display takes one, and the frames of the drag then wait for a
//! buffer.
//!
//! The same thread asks for the display's fastest refresh rate while a finger is down and for a
//! while after, as many phones run an app at 60 Hz until it asks. It asks through the surface,
//! and where the display does not follow that, through the window's preferred rate too, which
//! lays the window out again. `setprop debug.winit.fast 0` turns all of it off.
use std::cell::Cell;
use std::ffi::{c_void, CStr};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use android_activity::{AndroidApp, AndroidAppWaker};
use ndk::looper::{ForeignLooper, ThreadLooper};
use ndk::native_window::NativeWindow;

use super::{refresh_rate, SharedFlagSetter};
use crate::platform_impl::android_fast::{Follow, Touched};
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
type SetFrameRate = unsafe extern "C" fn(*mut c_void, f32, i8) -> i32;

/// `ANATIVEWINDOW_FRAME_RATE_COMPATIBILITY_DEFAULT`
const COMPATIBILITY_DEFAULT: i8 = 0;
/// How often a window at the fast rate that draws nothing looks whether to drop it. A display may
/// slow down by itself after 250 ms without a frame.
const LOOK_AGAIN: Duration = Duration::from_millis(150);

/// Whether the window may ask for the display's fastest refresh rate.
pub(crate) static FAST_WHILE_TOUCHED: AtomicBool = AtomicBool::new(true);

/// The choreographer and window functions, looked up at run time: `postFrameCallback64` needs
/// API 29, the refresh rate callback and the window's frame rate API 30, and the app may run on
/// older releases.
#[derive(Clone, Copy)]
struct Functions {
    get_instance: GetInstance,
    post_frame_callback: PostFrameCallback64,
    register_refresh_rate_callback: Option<RegisterRefreshRateCallback>,
    set_frame_rate: Option<SetFrameRate>,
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
                set_frame_rate: symbol(c"ANativeWindow_setFrameRate")
                    .map(|symbol| std::mem::transmute::<*mut c_void, SetFrameRate>(symbol)),
            })
        }
    }
}

struct Shared {
    pacer: Pacer,
    draw_now: DrawNow,
    exit: AtomicBool,
    redraw: SharedFlagSetter,
    main: AndroidAppWaker,
    /// The vsync of the redraw last let through, in `CLOCK_MONOTONIC` nanoseconds.
    last_vsync: AtomicI64,
    /// How long after its vsync each redraw began, in microseconds, for the log.
    lags: Mutex<Vec<u32>>,
    touched: Mutex<Touched>,
    surface: Mutex<Surface>,
    app: AndroidApp,
}

/// When the first redraw after a rest runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrawNow {
    /// At the next vsync.
    Off,
    /// At once, in place of the next vsync's frame.
    Ahead,
    /// At once, and the next vsync may draw again.
    Extra,
}

/// The surface the app draws to, and the frame rate it asks for.
#[derive(Default)]
struct Surface {
    window: Option<NativeWindow>,
    is_new: bool,
    /// 0 for none.
    rate: f32,
    /// The display's fastest rate, read when first needed.
    fastest: Option<f32>,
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
    pub(crate) fn start(redraw: SharedFlagSetter, app: &AndroidApp) -> Option<Self> {
        if system_property(c"debug.winit.vsync").as_deref() == Some("0") {
            debug!("off (debug.winit.vsync is 0)");
            return None;
        }
        let mut functions = Functions::load()?;
        if system_property(c"debug.winit.fast").as_deref() == Some("0") {
            debug!("never asks for the fastest rate (debug.winit.fast is 0)");
            functions.set_frame_rate = None;
        }
        let draw_now = match system_property(c"debug.winit.drawnow").as_deref() {
            Some("0") => DrawNow::Off,
            Some("2") => DrawNow::Extra,
            _ => DrawNow::Ahead,
        };
        if draw_now != DrawNow::Ahead {
            debug!("the first redraw after a rest: {draw_now:?} (debug.winit.drawnow)");
        }
        let shared = Arc::new(Shared {
            pacer: Pacer::new(),
            draw_now,
            exit: AtomicBool::new(false),
            redraw,
            main: app.create_waker(),
            last_vsync: AtomicI64::new(0),
            lags: Mutex::new(Vec::new()),
            touched: Mutex::new(Touched::new()),
            surface: Mutex::new(Surface::default()),
            app: app.clone(),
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
        if self.shared.draw_now == DrawNow::Off {
            if self.shared.pacer.request() {
                self.looper.wake();
            }
            return;
        }
        if self.shared.pacer.request_now(self.shared.draw_now == DrawNow::Ahead) {
            // No vsync is behind this frame, so its lag is not logged.
            self.shared.last_vsync.store(0, Ordering::Release);
            self.shared.redraw.set();
            self.shared.main.wake();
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

    /// The first finger came down, or the last one lifted.
    pub(crate) fn touch(&self, down: bool) {
        if self.shared.touched.lock().unwrap().touch(down, monotonic_nanos()) {
            self.looper.wake();
        }
    }

    /// The app has a new surface, or none. A new one asks for no rate yet.
    pub(crate) fn set_surface(&self, window: Option<NativeWindow>) {
        *self.shared.touched.lock().unwrap() = Touched::new();
        *self.shared.surface.lock().unwrap() =
            Surface { window, is_new: true, ..Surface::default() };
        self.looper.wake();
    }

    /// The display may have other rates now.
    pub(crate) fn display_changed(&self) {
        self.shared.surface.lock().unwrap().fastest = None;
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
    follow: Cell<Follow>,
    /// When the surface last asked for a rate.
    asked: Cell<i64>,
    /// The rate the window prefers.
    preferred: Cell<f32>,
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
        follow: Cell::new(Follow::default()),
        asked: Cell::new(0),
        preferred: Cell::new(0.0),
    });
    let data = &*context as *const Context as *mut c_void;
    if let Some(register) = functions.register_refresh_rate_callback {
        unsafe { register(choreographer, Some(on_refresh_rate), data) };
    }
    let _ = sender.send(Some(looper.as_foreign().clone()));

    while !context.shared.exit.load(Ordering::Acquire) {
        context.post_if_running();
        let polled = if context.ask_for_rate() {
            looper.poll_once_timeout(LOOK_AGAIN)
        } else {
            looper.poll_once()
        };
        if polled.is_err() {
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

    /// Asks for the display's fastest rate, or stops asking. Returns whether it asks now.
    fn ask_for_rate(&self) -> bool {
        let Some(set_frame_rate) = self.functions.set_frame_rate else { return false };
        let now = monotonic_nanos();
        let fast = FAST_WHILE_TOUCHED.load(Ordering::Relaxed)
            && self.shared.touched.lock().unwrap().fast(now);

        let mut surface = self.shared.surface.lock().unwrap();
        let window = surface.window.clone();
        let rate = if fast && window.is_some() {
            *surface
                .fastest
                .get_or_insert_with(|| refresh_rate::fastest(&self.shared.app).unwrap_or(0.0))
        } else {
            0.0
        };
        let changed = rate != std::mem::replace(&mut surface.rate, rate);
        let is_new = std::mem::take(&mut surface.is_new);
        drop(surface);

        let mut follow = if is_new { Follow::default() } else { self.follow.get() };
        follow.asked(rate, changed, now);
        self.follow.set(follow);

        // Some displays that need the window's preference come back badly from slowing down while
        // it is set. Asking again counts as activity, which keeps them from it.
        let again = follow.is_deaf()
            && rate > 0.0
            && now - self.asked.get() > LOOK_AGAIN.as_nanos() as i64 / 2;

        if let Some(window) = window.filter(|_| changed || again) {
            self.asked.set(now);
            // Only a switch the eye cannot see: the default for this call.
            let status = unsafe {
                set_frame_rate(window.ptr().as_ptr().cast(), rate, COMPATIBILITY_DEFAULT)
            };
            if changed {
                debug!("asked for {rate:.1} Hz (status {status})");
            }
        }

        let preferred = if follow.is_deaf() { rate } else { 0.0 };
        if preferred != self.preferred.replace(preferred) {
            refresh_rate::prefer(&self.shared.app, preferred);
        }
        rate > 0.0
    }

    fn vsync(&self, at: i64) {
        self.posted.set(false);
        let mut follow = self.follow.get();
        follow.vsync(at);
        self.follow.set(follow);
        let (first, vsyncs, redraws) = self.run.get().unwrap_or((at, 0, 0));
        match self.shared.pacer.on_vsync() {
            Vsync::Draw => {
                self.run.set(Some((first, vsyncs + 1, redraws + 1)));
                self.last.set(at);
                self.shared.last_vsync.store(at, Ordering::Release);
                self.shared.redraw.set();
                self.shared.main.wake();
            },
            Vsync::Wait => self.run.set(Some((first, vsyncs + 1, redraws))),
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
