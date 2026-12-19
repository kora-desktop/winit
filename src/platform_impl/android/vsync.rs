//! Paces `RedrawRequested` with `AChoreographer` frame callbacks, so frames start on the
//! display's vsync, once per refresh, instead of as soon as a redraw is asked for and then
//! waiting in `eglSwapBuffers` or `vkAcquireNextImageKHR` for a free buffer.
//!
//! The callbacks run on a thread of their own: the choreographer needs a looper, and the main
//! looper's poll in `android-activity` does not expect callbacks. `setprop debug.winit.vsync 0`
//! turns pacing off, for comparing.
//!
//! A redraw asked for while nothing is drawn (the first after a rest, such as the first move of a
//! touch) runs at once instead of at the next vsync, which is up to a refresh away. Each vsync
//! callback tells when the display takes the next frames from the queue (its latches, from the
//! frame timeline, API 33). The next vsync draws nothing when its frame could reach the display
//! at the latch of the frame drawn at once: the two would share a refresh, and every frame after
//! would wait a refresh in the queue. Otherwise it draws, and so does every vsync after it, as
//! with `0` below. Before API 33 the latches are estimated from the display's vsync offsets, as
//! Android's frame pacing library does, and only tell whether the last frame was taken: nothing
//! tells when the app queues its frame, so the next vsync draws nothing only while the frame
//! drawn at once is still drawn. The first vsync after each new surface logs, at info level,
//! which of these the window uses and what the display told.
//!
//! `setprop debug.winit.drawnow` picks the rule, for comparing: `0` waits for the vsync, `1`
//! takes the frame drawn at once for the next vsync's (that vsync draws nothing, which leaves a
//! refresh without a frame when the display took it sooner), `2` also draws on the next vsync
//! (a second frame for one refresh when the display took it later), and `3`, the default, the
//! rule above. `debug.winit.latchmargin` sets how long before a latch, in microseconds, a frame
//! must be queued to count as taken by it.
//!
//! The same thread asks for the display's fastest refresh rate while a finger is down and for a
//! while after, as many phones run an app at 60 Hz until it asks. It asks through the surface,
//! and where the display does not follow that, through the window's preferred rate too, which
//! lays the window out again. `setprop debug.winit.fast 0` turns all of it off.
use std::cell::{Cell, RefCell};
use std::ffi::{c_void, CStr};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use android_activity::{AndroidApp, AndroidAppWaker};
use jni::objects::JObject;
use jni::{jni_sig, jni_str, JavaVM};
use ndk::looper::{ForeignLooper, ThreadLooper};
use ndk::native_window::NativeWindow;

use super::{refresh_rate, SharedFlagSetter};
use crate::platform::android::{FrameTimeline as AndroidFrameTimeline, FrameTimelines};
use crate::platform_impl::android_fast::{Follow, Touched};
use crate::platform_impl::android_pacer::{
    drawn_vsync, near_period, Asked, DrawNow, Gaps, Pacer, Slots, Vsync,
};

macro_rules! debug {
    ($($arg:tt)*) => {
        tracing::debug!(target: "winit::android::vsync", $($arg)*)
    };
}

macro_rules! info {
    ($($arg:tt)*) => {
        tracing::info!(target: "winit::android::vsync", $($arg)*)
    };
}

type FrameCallback = unsafe extern "C" fn(i64, *mut c_void);
type GetInstance = unsafe extern "C" fn() -> *mut c_void;
type PostFrameCallback64 = unsafe extern "C" fn(*mut c_void, Option<FrameCallback>, *mut c_void);
type RegisterRefreshRateCallback =
    unsafe extern "C" fn(*mut c_void, Option<FrameCallback>, *mut c_void);
type SetFrameRate = unsafe extern "C" fn(*mut c_void, f32, i8) -> i32;
type VsyncCallback = unsafe extern "C" fn(*const c_void, *mut c_void);
type PostVsyncCallback = unsafe extern "C" fn(*mut c_void, Option<VsyncCallback>, *mut c_void);
type FrameData = unsafe extern "C" fn(*const c_void) -> i64;
type FrameDataCount = unsafe extern "C" fn(*const c_void) -> usize;
type FrameTimeline = unsafe extern "C" fn(*const c_void, usize) -> i64;

/// `ANATIVEWINDOW_FRAME_RATE_COMPATIBILITY_DEFAULT`
const COMPATIBILITY_DEFAULT: i8 = 0;
/// How often a window at the fast rate that draws nothing looks whether to drop it. A display may
/// slow down by itself after 250 ms without a frame.
const LOOK_AGAIN: Duration = Duration::from_millis(150);

/// Whether the window may ask for the display's fastest refresh rate.
pub(crate) static FAST_WHILE_TOUCHED: AtomicBool = AtomicBool::new(true);

/// What `setprop debug.winit.resample` says of touch resampling whatever the app asks, for
/// comparing: `0` is off, `1` on.
pub(crate) fn forced_resampling() -> Option<bool> {
    match system_property(c"debug.winit.resample").as_deref() {
        Some("0") => Some(false),
        Some("1") => Some(true),
        _ => None,
    }
}

/// The choreographer and window functions, looked up at run time: `postFrameCallback64` needs
/// API 29, the refresh rate callback and the window's frame rate API 30, the frame timeline
/// API 33, and the app may run on older releases.
#[derive(Clone, Copy)]
struct Functions {
    get_instance: GetInstance,
    post_frame_callback: PostFrameCallback64,
    register_refresh_rate_callback: Option<RegisterRefreshRateCallback>,
    set_frame_rate: Option<SetFrameRate>,
    timelines: Option<Timelines>,
}

/// `AChoreographer_postVsyncCallback` and the `AChoreographerFrameCallbackData` getters.
#[derive(Clone, Copy)]
struct Timelines {
    post: PostVsyncCallback,
    frame_time: FrameData,
    count: FrameDataCount,
    preferred: FrameDataCount,
    presented: FrameTimeline,
    deadline: FrameTimeline,
    vsync_id: FrameTimeline,
}

impl Timelines {
    /// # Safety
    ///
    /// `symbol` looks up the symbols of `libandroid.so`.
    unsafe fn load(symbol: impl Fn(&CStr) -> Option<*mut c_void>) -> Option<Self> {
        unsafe {
            Some(Self {
                post: std::mem::transmute::<*mut c_void, PostVsyncCallback>(symbol(
                    c"AChoreographer_postVsyncCallback",
                )?),
                frame_time: std::mem::transmute::<*mut c_void, FrameData>(symbol(
                    c"AChoreographerFrameCallbackData_getFrameTimeNanos",
                )?),
                count: std::mem::transmute::<*mut c_void, FrameDataCount>(symbol(
                    c"AChoreographerFrameCallbackData_getFrameTimelinesLength",
                )?),
                preferred: std::mem::transmute::<*mut c_void, FrameDataCount>(symbol(
                    c"AChoreographerFrameCallbackData_getPreferredFrameTimelineIndex",
                )?),
                presented: std::mem::transmute::<*mut c_void, FrameTimeline>(symbol(
                    c"AChoreographerFrameCallbackData_getFrameTimelineExpectedPresentationTimeNanos",
                )?),
                deadline: std::mem::transmute::<*mut c_void, FrameTimeline>(symbol(
                    c"AChoreographerFrameCallbackData_getFrameTimelineDeadlineNanos",
                )?),
                vsync_id: std::mem::transmute::<*mut c_void, FrameTimeline>(symbol(
                    c"AChoreographerFrameCallbackData_getFrameTimelineVsyncId",
                )?),
            })
        }
    }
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
                timelines: Timelines::load(&symbol),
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
    /// The app asked for a redraw since it last heard that a finger moved.
    asked: AtomicBool,
    /// The last vsync callback, and the time since the one before it, for the vsync a frame
    /// drawn at once stands for.
    seen_vsync: AtomicI64,
    seen_period: AtomicI64,
    /// The vsync whose frame the redraw drawn at once stands for; 0 when not known.
    ahead_vsync: AtomicI64,
    /// The next vsync logs how the latches are known: the window has a new surface.
    tell: AtomicBool,
    /// How long after its vsync each redraw began, in microseconds, for the log.
    lags: Mutex<Vec<u32>>,
    touched: Mutex<Touched>,
    surface: Mutex<Surface>,
    /// The frame timelines of the last vsync callback.
    timelines: Mutex<Option<FrameTimelines>>,
    /// Those of the last vsync that let a redraw through.
    let_through: Mutex<Option<FrameTimelines>>,
    /// Those of the vsync behind the redraw being drawn, or last drawn.
    drawing: Mutex<Option<FrameTimelines>>,
    app: AndroidApp,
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
            info!("off (debug.winit.vsync is 0): redraws run when asked for");
            return None;
        }
        let Some(mut functions) = Functions::load() else {
            info!("no choreographer (API < 29): redraws run when asked for");
            return None;
        };
        if system_property(c"debug.winit.fast").as_deref() == Some("0") {
            debug!("never asks for the fastest rate (debug.winit.fast is 0)");
            functions.set_frame_rate = None;
        }
        let draw_now = match system_property(c"debug.winit.drawnow").as_deref() {
            Some("0") => DrawNow::Off,
            Some("1") => DrawNow::Ahead,
            Some("2") => DrawNow::Extra,
            _ => DrawNow::Latch,
        };
        if draw_now != DrawNow::Latch {
            debug!("the first redraw after a rest: {draw_now:?} (debug.winit.drawnow)");
        } else if functions.timelines.is_none() {
            debug!("no frame timeline: latches estimated from the display's vsync offsets");
        }
        let pacer = Pacer::new();
        if draw_now == DrawNow::Latch && functions.timelines.is_none() {
            pacer.estimate_latches();
        }
        let margin =
            system_property(c"debug.winit.latchmargin").and_then(|m| m.parse::<i64>().ok());
        if let Some(margin) = margin {
            debug!("a frame counts as taken by a latch {margin} us before it");
            pacer.set_margin(margin * 1000);
        }
        let shared = Arc::new(Shared {
            pacer,
            draw_now,
            exit: AtomicBool::new(false),
            redraw,
            main: app.create_waker(),
            last_vsync: AtomicI64::new(0),
            asked: AtomicBool::new(false),
            seen_vsync: AtomicI64::new(0),
            seen_period: AtomicI64::new(0),
            ahead_vsync: AtomicI64::new(0),
            tell: AtomicBool::new(true),
            lags: Mutex::new(Vec::new()),
            touched: Mutex::new(Touched::new()),
            surface: Mutex::new(Surface::default()),
            timelines: Mutex::new(None),
            let_through: Mutex::new(None),
            drawing: Mutex::new(None),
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

    /// The app asks for a redraw.
    pub(crate) fn request(&self) {
        self.shared.asked.store(true, Ordering::Release);
        self.ask();
    }

    /// Asks for the redraw that tells the app of a move held for it.
    pub(crate) fn ask(&self) {
        match self.shared.pacer.ask(self.shared.draw_now, monotonic_nanos()) {
            Asked::DrawNow => {
                // No vsync is behind this frame, so its lag is not logged.
                self.shared.last_vsync.store(0, Ordering::Release);
                let now = monotonic_nanos();
                let ahead = self.shared.pacer.reached_vsync(now).or_else(|| {
                    drawn_vsync(
                        self.shared.seen_vsync.load(Ordering::Acquire),
                        self.shared.seen_period.load(Ordering::Acquire),
                        now,
                        self.shared.pacer.drew_ahead(),
                    )
                });
                self.shared.ahead_vsync.store(ahead.unwrap_or(0), Ordering::Release);
                self.shared.redraw.set();
                self.shared.main.wake();
                self.looper.wake();
            },
            Asked::Wake => self.looper.wake(),
            Asked::Wait => {},
        }
    }

    /// Notes that a redraw begins now, for the pacer and for the log of how long after their
    /// vsync redraws begin.
    pub(crate) fn redraw_began(&self) {
        self.shared.pacer.redraw_began(monotonic_nanos());
        let vsync = self.shared.last_vsync.load(Ordering::Acquire);
        // A vsync that comes while this redraw is drawn lets the next one through, not this.
        *self.shared.drawing.lock().unwrap() = match vsync {
            0 => None,
            _ => *self.shared.let_through.lock().unwrap(),
        };
        if vsync == 0 || !self.shared.pacer.running() {
            return;
        }
        let lag = (monotonic_nanos() - vsync).max(0) / 1000;
        let mut lags = self.shared.lags.lock().unwrap();
        if lags.len() < 10_000 {
            lags.push(lag.min(u32::MAX as i64) as u32);
        }
    }

    /// Notes that a redraw ended now.
    pub(crate) fn redraw_ended(&self) {
        self.shared.pacer.redraw_ended(monotonic_nanos());
    }

    /// Notes that the app queued a frame now, on any thread.
    pub(crate) fn frame_queued(&self) {
        self.shared.pacer.presented(monotonic_nanos());
    }

    /// The vsync of the redraw last let through; `None` when no vsync was behind it.
    pub(crate) fn frame_time(&self) -> Option<Instant> {
        match self.shared.last_vsync.load(Ordering::Acquire) {
            0 => None,
            // `Instant` reads `CLOCK_MONOTONIC` too, but cannot be made from its nanoseconds.
            vsync => {
                let ago = (monotonic_nanos() - vsync).max(0) as u64;
                Instant::now().checked_sub(Duration::from_nanos(ago))
            },
        }
    }

    /// The frame timelines of the vsync behind the redraw being drawn, or last drawn; `None`
    /// for a redraw drawn at once.
    pub(crate) fn frame_timelines(&self) -> Option<FrameTimelines> {
        *self.shared.drawing.lock().unwrap()
    }

    /// The next vsync draws nothing (see [`Pacer::skip_next`]).
    pub(crate) fn skip_next_vsync(&self) {
        self.shared.pacer.skip_next(monotonic_nanos());
    }

    /// The vsync of the redraw last let through, in `CLOCK_MONOTONIC` nanoseconds, or for a
    /// redraw drawn at once, the vsync it stands for.
    pub(crate) fn frame_nanos(&self) -> Option<i64> {
        [&self.shared.last_vsync, &self.shared.ahead_vsync]
            .into_iter()
            .map(|vsync| vsync.load(Ordering::Acquire))
            .find(|vsync| *vsync != 0)
    }

    /// The app is about to hear that a finger moved.
    pub(crate) fn tells_move(&self) {
        self.shared.asked.store(false, Ordering::Release);
    }

    /// Whether frames are being drawn, and the app answers moves by asking for them. An app that
    /// does not would otherwise redraw for as long as a finger moves.
    pub(crate) fn draws_moves(&self) -> bool {
        self.shared.pacer.running() && self.shared.asked.load(Ordering::Acquire)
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
        if window.is_some() {
            self.shared.tell.store(true, Ordering::Release);
        }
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
    /// Without the frame timeline, when latches come after a frame time, and their period.
    estimate: Cell<Option<Slots>>,
    /// When to read the vsync offsets again, and how many more times, while the display has not
    /// told its new mode.
    reread: Cell<Option<(i64, u8)>>,
    /// Without the frame timeline, the frame time of the last callback of the current run, or 0,
    /// and the last time between two callbacks in a row.
    frame: Cell<i64>,
    gap: Cell<i64>,
    gaps: Cell<Gaps>,
    /// How the latches are known, for the log.
    path: RefCell<Path>,
}

/// How the latches are known.
#[derive(Debug, Clone, PartialEq)]
enum Path {
    /// Another rule than [`DrawNow::Latch`], which needs none.
    Rule(DrawNow),
    /// From the frame timeline.
    Timeline,
    Estimated(Slots, Offsets),
    /// Not estimated: the display's offsets could not be read.
    Unread(String),
    /// Not estimated: the display tells values that cannot be right.
    Implausible(Offsets),
    /// Not estimated: the display tells another rate than the vsyncs come at, as it has not told
    /// its new mode yet.
    Disagrees(Offsets, i64),
    /// Not estimated: the vsyncs came this far apart, off the estimate's period.
    Dropped(i64),
}

/// What `Display` tells of its vsyncs.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Offsets {
    rate: f32,
    app: i64,
    presentation_deadline: i64,
}

fn ms(nanos: i64) -> f64 {
    nanos as f64 / 1e6
}

impl fmt::Display for Offsets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:.1} Hz, app vsync offset {:.2} ms, presentation deadline {:.2} ms",
            self.rate,
            ms(self.app),
            ms(self.presentation_deadline)
        )
    }
}

impl fmt::Display for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const NONE: &str = "a frame is drawn at once from 3.5 ms after the last is queued, and \
                            the next vsync draws nothing only while it is drawn";
        match self {
            Path::Rule(rule) => write!(f, "{rule:?} (debug.winit.drawnow), which needs no latches"),
            Path::Timeline => write!(f, "Latch, latches from the frame timeline"),
            Path::Estimated(latches, offsets) => write!(
                f,
                "Latch, latches estimated {:.2} ms after each frame time, every {:.2} ms \
                 ({offsets}); the vsync after a frame drawn at once draws nothing while its frame \
                 would reach the display with it, by when the app tells it queued that frame, or \
                 else only while it is drawn",
                ms(latches.deadline),
                ms(latches.period)
            ),
            Path::Unread(error) => {
                write!(f, "Latch, no latch estimate (offsets unread: {error}); {NONE}")
            },
            Path::Implausible(offsets) => {
                write!(f, "Latch, no latch estimate (the display tells {offsets}); {NONE}")
            },
            Path::Disagrees(offsets, period) => write!(
                f,
                "Latch, no latch estimate (the display tells {offsets}, vsyncs come every {:.2} \
                 ms); {NONE}",
                ms(*period)
            ),
            // The pacer keeps the period of the dropped estimate.
            Path::Dropped(gap) => write!(
                f,
                "Latch, no latch estimate (vsyncs {:.2} ms apart); a frame is drawn at once from \
                 a refresh and 3.5 ms after the last is queued, and the next vsync draws nothing \
                 only while it is drawn",
                ms(*gap)
            ),
        }
    }
}

fn run(functions: Functions, shared: Arc<Shared>, sender: mpsc::SyncSender<Option<ForeignLooper>>) {
    let looper = ThreadLooper::prepare();
    let choreographer = unsafe { (functions.get_instance)() };
    if choreographer.is_null() {
        let _ = sender.send(None);
        return;
    }
    let path = match (shared.draw_now, functions.timelines) {
        (DrawNow::Latch, Some(_)) => Path::Timeline,
        (DrawNow::Latch, None) => Path::Unread("not read yet".into()),
        (rule, _) => Path::Rule(rule),
    };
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
        estimate: Cell::new(None),
        reread: Cell::new(None),
        frame: Cell::new(0),
        gap: Cell::new(0),
        gaps: Cell::new(Gaps::default()),
        path: RefCell::new(path),
    });
    let data = &*context as *const Context as *mut c_void;
    if let Some(register) = functions.register_refresh_rate_callback {
        unsafe { register(choreographer, Some(on_refresh_rate), data) };
    }
    let _ = sender.send(Some(looper.as_foreign().clone()));
    context.estimate_latches();

    while !context.shared.exit.load(Ordering::Acquire) {
        context.post_if_running();
        context.estimate_again();
        let rate = context.ask_for_rate().then_some(LOOK_AGAIN);
        let reread = context.reread.get().map(|(at, _)| {
            // The looper counts whole milliseconds and drops the rest: round up, never early.
            let left = (at - monotonic_nanos()).max(0) as u64;
            Duration::from_millis((left + 999_999) / 1_000_000)
        });
        let polled = match rate.into_iter().chain(reread).min() {
            Some(timeout) => looper.poll_once_timeout(timeout),
            None => looper.poll_once(),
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
                match self.functions.timelines {
                    Some(timelines) => (timelines.post)(self.choreographer, Some(on_vsync), data),
                    None => (self.functions.post_frame_callback)(
                        self.choreographer,
                        Some(on_frame),
                        data,
                    ),
                }
            };
        }
    }

    /// The slots a vsync callback tells, from its preferred frame timeline.
    ///
    /// # Safety
    ///
    /// `data` is the `AChoreographerFrameCallbackData` of a callback that runs.
    unsafe fn slots(&self, timelines: &Timelines, data: *const c_void) -> Option<Slots> {
        let (count, preferred) = unsafe { ((timelines.count)(data), (timelines.preferred)(data)) };
        if preferred >= count {
            return None;
        }
        let deadline = unsafe { (timelines.deadline)(data, preferred) };
        let period = if count >= 2 {
            let index = preferred.min(count - 2);
            unsafe { (timelines.presented)(data, index + 1) - (timelines.presented)(data, index) }
        } else {
            self.period.get()
        };
        (period > 0).then_some(Slots { deadline, period, spread: 0 })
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

    fn vsync(&self, at: i64, slots: Option<Slots>) {
        self.posted.set(false);
        let before = self.shared.seen_vsync.swap(at, Ordering::AcqRel);
        // The display's period where it tells it; a rest leaves a gap of many.
        let period = Some(self.period.get())
            .filter(|period| *period > 0)
            .or(Some(at - before).filter(|gap| before > 0 && (1..50_000_000).contains(gap)));
        if let Some(period) = period {
            self.shared.seen_period.store(period, Ordering::Release);
        }
        if self.shared.tell.swap(false, Ordering::AcqRel) {
            info!("the first redraw after a rest: {}", self.path.borrow());
        }
        let mut follow = self.follow.get();
        follow.vsync(at);
        self.follow.set(follow);
        let (first, vsyncs, redraws) = self.run.get().unwrap_or((at, 0, 0));
        match self.shared.pacer.on_vsync(slots, at) {
            Vsync::Draw => {
                self.run.set(Some((first, vsyncs + 1, redraws + 1)));
                *self.shared.let_through.lock().unwrap() = *self.shared.timelines.lock().unwrap();
                self.last.set(at);
                self.shared.last_vsync.store(at, Ordering::Release);
                self.shared.redraw.set();
                self.shared.main.wake();
            },
            Vsync::Wait => self.run.set(Some((first, vsyncs + 1, redraws))),
            Vsync::Rest => {
                self.run.set(None);
                self.frame.set(0);
                self.gaps.set(Gaps::default());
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
            self.reread.set(None);
            self.estimate_latches();
        }
    }

    fn estimate_again(&self) {
        if let Some((at, _)) = self.reread.get() {
            if monotonic_nanos() >= at {
                self.estimate_latches();
            }
        }
    }

    /// Reads the display's vsync offsets again, without the frame timeline.
    fn estimate_latches(&self) {
        if self.functions.timelines.is_some() || self.shared.draw_now != DrawNow::Latch {
            return;
        }
        let offsets = offsets(&self.shared.app);
        let read = offsets.as_ref().ok().and_then(|offsets| {
            Slots::from_display(offsets.rate, offsets.app, offsets.presentation_deadline)
        });
        // Before API 30 no callback tells the period: the time between two vsyncs does.
        let period = match self.period.get() {
            0 => self.gap.get(),
            period => period,
        };
        let estimate = read.filter(|latches| period == 0 || near_period(latches.period, period));
        // The display may not have told its new mode yet: read again in a while, a few times.
        self.reread.set(match (read, estimate, self.reread.get()) {
            (Some(_), None, None) => Some((monotonic_nanos() + REREAD, 10)),
            (Some(_), None, Some((_, left @ 1..))) => Some((monotonic_nanos() + REREAD, left - 1)),
            _ => None,
        });
        self.set_path(match (offsets, estimate) {
            (Err(error), _) => Path::Unread(error.to_string()),
            (Ok(offsets), Some(latches)) => Path::Estimated(latches, offsets),
            (Ok(offsets), None) if read.is_none() => Path::Implausible(offsets),
            (Ok(offsets), None) => Path::Disagrees(offsets, period),
        });
        self.estimate.set(estimate);
    }

    fn set_path(&self, path: Path) {
        if path != *self.path.borrow() {
            debug!("the first redraw after a rest: {path}");
            *self.path.borrow_mut() = path;
        }
    }
}

unsafe extern "C" fn on_frame(frame_time_nanos: i64, data: *mut c_void) {
    let context = unsafe { &*(data as *const Context) };
    let last = context.frame.replace(frame_time_nanos);
    if last != 0 {
        let gap = frame_time_nanos - last;
        context.gap.set(gap);
        // The display changed its mode without telling (no refresh rate callback before API 30,
        // or not yet): drop the estimate until the offsets read again agree with the vsyncs.
        if let Some(latches) = context.estimate.get() {
            let mut gaps = context.gaps.get();
            if gaps.switched(latches.period, gap) && context.reread.get().is_none() {
                context.set_path(Path::Dropped(gap));
                context.estimate.set(None);
                context.reread.set(Some((frame_time_nanos + REREAD, 10)));
            }
            context.gaps.set(gaps);
        }
    }
    let slots = context.estimate.get().map(|latches| {
        let deadline = frame_time_nanos + latches.deadline;
        Slots { deadline, ..latches }
    });
    context.vsync(frame_time_nanos, slots);
}

/// How long to wait before reading the display's vsync offsets again.
const REREAD: i64 = 100_000_000;

/// What the display tells of its vsyncs, from which [`Slots::from_display`] estimates its latches.
fn offsets(app: &AndroidApp) -> jni::errors::Result<Offsets> {
    // SAFETY: android-activity keeps the VM alive while `app` exists.
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
    let activity = app.activity_as_ptr() as jni::sys::jobject;
    vm.attach_current_thread(|env| -> jni::errors::Result<Offsets> {
        // SAFETY: a global reference android-activity owns and keeps alive with `app`.
        let activity = unsafe { env.as_cast_raw::<JObject<'_>>(&activity)? };
        let manager = env
            .call_method(
                &activity,
                jni_str!("getWindowManager"),
                jni_sig!("()Landroid/view/WindowManager;"),
                &[],
            )?
            .l()?;
        let display = env
            .call_method(
                &manager,
                jni_str!("getDefaultDisplay"),
                jni_sig!("()Landroid/view/Display;"),
                &[],
            )?
            .l()?;
        let offset = env
            .call_method(&display, jni_str!("getAppVsyncOffsetNanos"), jni_sig!("()J"), &[])?
            .j()?;
        let deadline = env
            .call_method(&display, jni_str!("getPresentationDeadlineNanos"), jni_sig!("()J"), &[])?
            .j()?;
        let rate =
            env.call_method(&display, jni_str!("getRefreshRate"), jni_sig!("()F"), &[])?.f()?;
        Ok(Offsets { rate, app: offset, presentation_deadline: deadline })
    })
}

unsafe extern "C" fn on_vsync(frame: *const c_void, data: *mut c_void) {
    let context = unsafe { &*(data as *const Context) };
    // Posted only with the frame timeline functions.
    let Some(timelines) = context.functions.timelines else { return };
    let (at, slots) = unsafe { ((timelines.frame_time)(frame), context.slots(&timelines, frame)) };
    let offered = unsafe { offered(&timelines, frame, at) };
    *context.shared.timelines.lock().unwrap() = Some(offered);
    context.vsync(at, slots);
}

/// The refreshes a vsync callback offers.
///
/// # Safety
///
/// `data` is the `AChoreographerFrameCallbackData` of a callback that runs.
unsafe fn offered(timelines: &Timelines, data: *const c_void, frame_time: i64) -> FrameTimelines {
    let (count, preferred) = unsafe { ((timelines.count)(data), (timelines.preferred)(data)) };
    FrameTimelines::new(
        frame_time,
        preferred,
        (0..count.min(FrameTimelines::CAPACITY)).map(|index| unsafe {
            AndroidFrameTimeline {
                vsync_id: (timelines.vsync_id)(data, index),
                expected_presentation_time: (timelines.presented)(data, index),
                deadline: (timelines.deadline)(data, index),
            }
        }),
    )
}

unsafe extern "C" fn on_refresh_rate(period_nanos: i64, data: *mut c_void) {
    let context = unsafe { &*(data as *const Context) };
    context.refresh_rate(period_nanos);
}

/// The clock of the choreographer's frame times.
pub(crate) fn monotonic_nanos() -> i64 {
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
