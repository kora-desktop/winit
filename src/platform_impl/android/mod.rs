use std::cell::Cell;
use std::collections::VecDeque;
use std::hash::Hash;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use android_activity::input::{
    ImeOptions, InputEvent, InputType, KeyAction, Keycode, MotionAction, MotionEvent,
    TextInputAction, TextInputState, TextSpan, ToolType,
};
use android_activity::{
    AndroidApp, AndroidAppWaker, ConfigurationRef, InputStatus, MainEvent, Rect,
};
use ndk::configuration::UiModeNight;
use tracing::{debug, trace, warn};

use crate::cursor::Cursor;
use crate::dpi::{PhysicalPosition, PhysicalSize, Position, Size};
use crate::error;
use crate::error::EventLoopError;
use crate::event::{self, Force, InnerSizeWriter, StartCause};
use crate::event_loop::{self, ActiveEventLoop as RootAEL, ControlFlow, DeviceEvents};
use crate::keyboard::{Key, KeyLocation, NamedKey};
use crate::platform::pump_events::PumpStatus;
use crate::platform_impl::android_reopen::{PutAway, ReopenOnTap, SLOP};
use crate::platform_impl::android_resample::{
    is_touchscreen, resampling, Finger, Resampler, Sample,
};
use crate::platform_impl::{ime_text as ime, Fullscreen};
use crate::window::{
    self, CursorGrabMode, CustomCursor, CustomCursorSource, ImePurpose, ResizeDirection, Theme,
    WindowButtons, WindowLevel,
};

mod insets;
mod keycodes;
mod refresh_rate;
mod vsync;

use vsync::VsyncHandle;
pub(crate) use vsync::FAST_WHILE_TOUCHED;

pub(crate) use crate::cursor::{
    NoCustomCursor as PlatformCustomCursor, NoCustomCursor as PlatformCustomCursorSource,
};
pub(crate) use crate::icon::NoIcon as PlatformIcon;

static HAS_FOCUS: AtomicBool = AtomicBool::new(true);
/// Set while the app takes no text input; the soft keyboard's text events are dropped then.
static IME_DISABLED: AtomicBool = AtomicBool::new(false);
/// Set while the app asks for the soft keyboard, whether or not it is on screen.
static KEYBOARD_WANTED: AtomicBool = AtomicBool::new(false);
/// Set from when the person leaves with the soft keyboard put away until they touch the window or
/// press a key: a field that has the focus still does not bring it up.
static KEYBOARD_STAYS_AWAY: AtomicBool = AtomicBool::new(false);
/// Set by the app when a tap was not for its text field, until the end of the next frame; see
/// `leave_keyboard_hidden`.
pub(crate) static TAPPED_BESIDE_FIELD: AtomicBool = AtomicBool::new(false);
/// Whether the app wants moves placed for its frames: 0 when it did not say, 1 no, 2 yes; see
/// `set_touch_resampling`.
static TOUCH_RESAMPLING: AtomicU8 = AtomicU8::new(0);
/// The time the fingers' place last told stands for while resampling, in `CLOCK_MONOTONIC`
/// nanoseconds; 0 when not resampling.
static TOUCH_TIME: AtomicI64 = AtomicI64::new(0);

pub(crate) fn set_touch_resampling(on: bool) {
    TOUCH_RESAMPLING.store(if on { 2 } else { 1 }, Ordering::Relaxed);
}

/// See `platform::android::touch_time`.
pub(crate) fn touch_time() -> Option<Instant> {
    let time = TOUCH_TIME.load(Ordering::Relaxed);
    let ago = (time != 0).then(|| (vsync::monotonic_nanos() - time).max(0) as u64)?;
    Instant::now().checked_sub(Duration::from_nanos(ago))
}
/// Counts the times the window cleared the soft keyboard's text.
static IME_RESETS: AtomicUsize = AtomicUsize::new(0);
/// The soft keyboard's text against the app's; the window reads it when the app's text changes.
static IME: Mutex<ime::ImeText> = Mutex::new(ime::ImeText::new());

fn finger(pointer: android_activity::input::Pointer<'_>) -> Finger {
    Finger {
        id: pointer.pointer_id(),
        x: pointer.x(),
        y: pointer.y(),
        pressure: pointer.pressure(),
    }
}

/// Where a motion event has the fingers.
fn sample(motion: &MotionEvent<'_>) -> Sample {
    Sample {
        device: motion.device_id(),
        time: motion.event_time(),
        fingers: motion.pointers().map(finger).collect(),
    }
}

/// Returns the minimum `Option<Duration>`, taking into account that `None`
/// equates to an infinite timeout, not a zero timeout (so can't just use
/// `Option::min`)
fn min_timeout(a: Option<Duration>, b: Option<Duration>) -> Option<Duration> {
    a.map_or(b, |a_timeout| b.map_or(Some(a_timeout), |b_timeout| Some(a_timeout.min(b_timeout))))
}

struct PeekableReceiver<T> {
    recv: mpsc::Receiver<T>,
    first: Option<T>,
}

impl<T> PeekableReceiver<T> {
    pub fn from_recv(recv: mpsc::Receiver<T>) -> Self {
        Self { recv, first: None }
    }

    pub fn has_incoming(&mut self) -> bool {
        if self.first.is_some() {
            return true;
        }
        match self.recv.try_recv() {
            Ok(v) => {
                self.first = Some(v);
                true
            },
            Err(mpsc::TryRecvError::Empty) => false,
            Err(mpsc::TryRecvError::Disconnected) => {
                warn!("Channel was disconnected when checking incoming");
                false
            },
        }
    }

    pub fn try_recv(&mut self) -> Result<T, mpsc::TryRecvError> {
        if let Some(first) = self.first.take() {
            return Ok(first);
        }
        self.recv.try_recv()
    }
}

#[derive(Clone)]
struct SharedFlagSetter {
    flag: Arc<AtomicBool>,
}
impl SharedFlagSetter {
    pub fn set(&self) -> bool {
        self.flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed).is_ok()
    }
}

struct SharedFlag {
    flag: Arc<AtomicBool>,
}

// Used for queuing redraws from arbitrary threads. We don't care how many
// times a redraw is requested (so don't actually need to queue any data,
// we just need to know at the start of a main loop iteration if a redraw
// was queued and be able to read and clear the state atomically)
impl SharedFlag {
    pub fn new() -> Self {
        Self { flag: Arc::new(AtomicBool::new(false)) }
    }

    pub fn setter(&self) -> SharedFlagSetter {
        SharedFlagSetter { flag: self.flag.clone() }
    }

    pub fn get_and_reset(&self) -> bool {
        self.flag.swap(false, std::sync::atomic::Ordering::AcqRel)
    }
}

#[derive(Clone)]
pub struct RedrawRequester {
    flag: SharedFlagSetter,
    waker: AndroidAppWaker,
    vsync: Option<VsyncHandle>,
}

impl RedrawRequester {
    fn new(flag: &SharedFlag, waker: AndroidAppWaker, vsync: Option<VsyncHandle>) -> Self {
        RedrawRequester { flag: flag.setter(), waker, vsync }
    }

    pub fn request_redraw(&self) {
        if let Some(vsync) = &self.vsync {
            // The vsync thread sets the flag and wakes the main loop at the next vsync.
            vsync.request();
            return;
        }
        if self.flag.set() {
            // Only explicitly try to wake up the main loop when the flag
            // value changes
            self.waker.wake();
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct KeyEventExtra {}

pub struct EventLoop<T: 'static> {
    pub(crate) android_app: AndroidApp,
    window_target: event_loop::ActiveEventLoop,
    redraw_flag: SharedFlag,
    user_events_sender: mpsc::Sender<T>,
    user_events_receiver: PeekableReceiver<T>, // must wake looper whenever something gets sent
    loop_running: bool,                        // Dispatched `NewEvents<Init>`
    running: bool,
    pending_redraw: bool,
    // A resize the app has not heard yet: it came while the app was paused or had no window.
    pending_resize: bool,
    vsync: Option<VsyncHandle>,
    cause: StartCause,
    ignore_volume_keys: bool,
    combining_accent: Option<char>,
    reopen_on_tap: ReopenOnTap,
    keyboard_put_away: PutAway,
    resampler: Resampler,
    forced_resampling: Option<bool>,
    // The theme the app was last told.
    theme: Option<Theme>,
}

/// The phone's light or dark mode.
fn system_theme(app: &AndroidApp) -> Option<Theme> {
    match app.config().ui_mode_night() {
        UiModeNight::Yes => Some(Theme::Dark),
        UiModeNight::No => Some(Theme::Light),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PlatformSpecificEventLoopAttributes {
    pub(crate) android_app: Option<AndroidApp>,
    pub(crate) ignore_volume_keys: bool,
}

impl Default for PlatformSpecificEventLoopAttributes {
    fn default() -> Self {
        Self { android_app: Default::default(), ignore_volume_keys: true }
    }
}

impl<T: 'static> Drop for EventLoop<T> {
    fn drop(&mut self) {
        if let Some(vsync) = &self.vsync {
            vsync.stop();
        }
        // A recreated activity runs `android_main` again in the same process.
        crate::event_loop::EventLoopBuilder::<()>::allow_event_loop_recreation();
    }
}

impl<T: 'static> EventLoop<T> {
    pub(crate) fn new(
        attributes: &PlatformSpecificEventLoopAttributes,
    ) -> Result<Self, EventLoopError> {
        let (user_events_sender, user_events_receiver) = mpsc::channel();

        let android_app = attributes.android_app.as_ref().expect(
            "An `AndroidApp` as passed to android_main() is required to create an `EventLoop` on \
             Android",
        );
        let redraw_flag = SharedFlag::new();
        let vsync = VsyncHandle::start(redraw_flag.setter(), android_app);

        Ok(Self {
            android_app: android_app.clone(),
            window_target: event_loop::ActiveEventLoop {
                p: ActiveEventLoop {
                    app: android_app.clone(),
                    control_flow: Cell::new(ControlFlow::default()),
                    exit: Cell::new(false),
                    redraw_requester: RedrawRequester::new(
                        &redraw_flag,
                        android_app.create_waker(),
                        vsync.clone(),
                    ),
                },
                _marker: PhantomData,
            },
            redraw_flag,
            user_events_sender,
            user_events_receiver: PeekableReceiver::from_recv(user_events_receiver),
            loop_running: false,
            running: false,
            pending_redraw: false,
            pending_resize: false,
            vsync,
            cause: StartCause::Init,
            ignore_volume_keys: attributes.ignore_volume_keys,
            combining_accent: None,
            reopen_on_tap: ReopenOnTap::default(),
            keyboard_put_away: PutAway::default(),
            resampler: Resampler::default(),
            forced_resampling: vsync::forced_resampling(),
            theme: system_theme(android_app),
        })
    }

    fn single_iteration<F>(&mut self, main_event: Option<MainEvent<'_>>, callback: &mut F)
    where
        F: FnMut(event::Event<T>, &RootAEL),
    {
        trace!("Mainloop iteration");

        let cause = self.cause;
        let mut pending_redraw = self.pending_redraw;
        let mut resized = self.pending_resize;

        callback(event::Event::NewEvents(cause), self.window_target());

        if let Some(event) = main_event {
            trace!("Handling main event {:?}", event);

            match event {
                MainEvent::InitWindow { .. } => {
                    if let Some(vsync) = &self.vsync {
                        vsync.set_surface(self.android_app.native_window());
                    }
                    callback(event::Event::Resumed, self.window_target());
                    // The new window can have another size than the last one: the phone turned
                    // while the app was away. GameActivity reports no resize for a new window.
                    resized = true;
                },
                MainEvent::TerminateWindow { .. } => {
                    if let Some(vsync) = &self.vsync {
                        vsync.set_surface(None);
                    }
                    callback(event::Event::Suspended, self.window_target());
                },
                MainEvent::WindowResized { .. } => resized = true,
                MainEvent::RedrawNeeded { .. } => pending_redraw = true,
                MainEvent::ContentRectChanged { .. } => {
                    warn!("TODO: find a way to notify application of content rect change");
                },
                MainEvent::GainedFocus => {
                    HAS_FOCUS.store(true, Ordering::Relaxed);
                    callback(
                        event::Event::WindowEvent {
                            window_id: window::WindowId(WindowId),
                            event: event::WindowEvent::Focused(true),
                        },
                        self.window_target(),
                    );
                },
                MainEvent::LostFocus => {
                    HAS_FOCUS.store(false, Ordering::Relaxed);
                    let put_away = self.keyboard_put_away.left(Instant::now());
                    KEYBOARD_STAYS_AWAY.store(put_away, Ordering::Relaxed);
                    callback(
                        event::Event::WindowEvent {
                            window_id: window::WindowId(WindowId),
                            event: event::WindowEvent::Focused(false),
                        },
                        self.window_target(),
                    );
                },
                MainEvent::ConfigChanged { .. } => {
                    if let Some(vsync) = &self.vsync {
                        vsync.display_changed();
                    }
                    let monitor = MonitorHandle::new(self.android_app.clone());
                    let old_scale_factor = monitor.scale_factor();
                    let scale_factor = monitor.scale_factor();
                    if (scale_factor - old_scale_factor).abs() < f64::EPSILON {
                        let new_inner_size = Arc::new(Mutex::new(
                            MonitorHandle::new(self.android_app.clone()).size(),
                        ));
                        let event = event::Event::WindowEvent {
                            window_id: window::WindowId(WindowId),
                            event: event::WindowEvent::ScaleFactorChanged {
                                inner_size_writer: InnerSizeWriter::new(Arc::downgrade(
                                    &new_inner_size,
                                )),
                                scale_factor,
                            },
                        };
                        callback(event, self.window_target());
                    }
                    let theme = system_theme(&self.android_app);
                    if let Some(theme) = theme.filter(|_| theme != self.theme) {
                        self.theme = Some(theme);
                        let event = event::Event::WindowEvent {
                            window_id: window::WindowId(WindowId),
                            event: event::WindowEvent::ThemeChanged(theme),
                        };
                        callback(event, self.window_target());
                    }
                },
                MainEvent::LowMemory => {
                    callback(event::Event::MemoryWarning, self.window_target());
                },
                MainEvent::Start => {
                    // XXX: how to forward this state to applications?
                    warn!("TODO: forward onStart notification to application");
                },
                MainEvent::Resume { .. } => {
                    debug!("App Resumed - is running");
                    self.running = true;
                },
                MainEvent::SaveState { .. } => {
                    // XXX: how to forward this state to applications?
                    // XXX: also how do we expose state restoration to apps?
                    warn!("TODO: forward saveState notification to application");
                },
                MainEvent::Pause => {
                    debug!("App Paused - stopped running");
                    self.running = false;
                },
                MainEvent::Stop => {
                    // XXX: how to forward this state to applications?
                    warn!("TODO: forward onStop notification to application");
                },
                MainEvent::Destroy => {
                    // The activity's onDestroy waits for `android_main` to return, so a
                    // running loop would hang its UI thread into an ANR. A recreated
                    // activity calls `android_main` again with a new loop.
                    debug!("App destroyed - exiting the event loop");
                    self.window_target.p.exit();
                },
                // The safe area moved; apps read it again on resize, as in later winit.
                MainEvent::InsetsChanged { .. } => {
                    resized = true;
                    if KEYBOARD_WANTED.load(Ordering::Relaxed) {
                        let shown = insets::keyboard(&self.android_app);
                        self.keyboard_put_away.seen(shown, Instant::now());
                    }
                },
                unknown => {
                    trace!("Unknown MainEvent {unknown:?} (ignored)");
                },
            }
        } else {
            trace!("No main event to handle");
        }

        // temporarily decouple `android_app` from `self` so we aren't holding
        // a borrow of `self` while iterating
        let android_app = self.android_app.clone();

        // Process input events
        match android_app.input_events_iter() {
            Ok(mut input_iter) => loop {
                let read_event =
                    input_iter.next(|event| self.handle_input_event(&android_app, event, callback));

                if !read_event {
                    break;
                }
            },
            Err(err) => {
                tracing::warn!("Failed to get input events iterator: {err:?}");
            },
        }

        // Empty the user event buffer
        {
            while let Ok(event) = self.user_events_receiver.try_recv() {
                callback(crate::event::Event::UserEvent(event), self.window_target());
            }
        }

        if self.running {
            // Without a window there is no size to report; the next window reports its own.
            let window_size = resized
                .then(|| self.android_app.native_window())
                .flatten()
                .map(|window| PhysicalSize::new(window.width() as _, window.height() as _));
            if let Some(size) = window_size {
                resized = false;
                let event = event::Event::WindowEvent {
                    window_id: window::WindowId(WindowId),
                    event: event::WindowEvent::Resized(size),
                };
                callback(event, self.window_target());
            }

            pending_redraw |= self.redraw_flag.get_and_reset();
            // The app takes in its events on `AboutToWait`, so a frame that tells of a move is
            // drawn by the next iteration, which follows at once.
            if pending_redraw && !self.tell_frame_moves(callback) {
                pending_redraw = false;
                if let Some(vsync) = &self.vsync {
                    vsync.redraw_began();
                }
                let event = event::Event::WindowEvent {
                    window_id: window::WindowId(WindowId),
                    event: event::WindowEvent::RedrawRequested,
                };
                callback(event, self.window_target());
                if let Some(vsync) = &self.vsync {
                    vsync.redraw_ended();
                }
                let beside = TAPPED_BESIDE_FIELD.swap(false, Ordering::Relaxed);
                if self.reopen_on_tap.drawn(beside) && KEYBOARD_WANTED.load(Ordering::Relaxed) {
                    self.android_app.show_soft_input(false);
                }
            }
        }

        // This is always the last event we dispatch before poll again
        callback(event::Event::AboutToWait, self.window_target());

        if self.reopen_on_tap.handled() {
            self.window_target.p.redraw_requester.request_redraw();
        }

        self.pending_redraw = pending_redraw;
        self.pending_resize = resized;
    }

    fn handle_input_event<F>(
        &mut self,
        android_app: &AndroidApp,
        event: &InputEvent<'_>,
        callback: &mut F,
    ) -> InputStatus
    where
        F: FnMut(event::Event<T>, &RootAEL),
    {
        if matches!(event, InputEvent::MotionEvent(_) | InputEvent::KeyEvent(_)) {
            KEYBOARD_STAYS_AWAY.store(false, Ordering::Relaxed);
        }
        let mut input_status = InputStatus::Handled;
        let resampled = matches!(event, InputEvent::MotionEvent(motion) if self.resamples(motion));
        if !resampled {
            // The app hears everything in the order it happened.
            let held = self.resampler.newest();
            self.tell_move(held, callback);
        }
        match event {
            InputEvent::MotionEvent(motion_event) if resampled => {
                self.follow_tap(android_app, motion_event);
                let answered = self.vsync.as_ref().is_some_and(VsyncHandle::draws_moves);
                let told = self.resampler.moved(sample(motion_event), answered);
                self.tell_move(told, callback);
                if let Some(vsync) = self.vsync.as_ref().filter(|_| self.resampler.holds()) {
                    vsync.ask();
                }
            },
            InputEvent::MotionEvent(motion_event) => {
                let action = motion_event.action();
                let down = matches!(action, MotionAction::Down | MotionAction::PointerDown);
                let lifted = matches!(action, MotionAction::Up | MotionAction::PointerUp)
                    .then(|| motion_event.pointer_at_index(motion_event.pointer_index()))
                    .and_then(|pointer| {
                        self.resampler.lift_place(&finger(pointer), motion_event.event_time())
                    });
                if down || action == MotionAction::Move {
                    let time = if self.resampling() { motion_event.event_time() } else { 0 };
                    TOUCH_TIME.store(time, Ordering::Relaxed);
                }
                self.resampler.restart(down.then(|| sample(motion_event)));
                let window_id = window::WindowId(WindowId);
                let device_id = event::DeviceId(DeviceId(motion_event.device_id()));

                if let Some(vsync) = &self.vsync {
                    match motion_event.action() {
                        MotionAction::Down => vsync.touch(true),
                        MotionAction::Up | MotionAction::Cancel => vsync.touch(false),
                        _ => {},
                    }
                }

                self.follow_tap(android_app, motion_event);

                let phase = match motion_event.action() {
                    MotionAction::Down | MotionAction::PointerDown => {
                        Some(event::TouchPhase::Started)
                    },
                    MotionAction::Up | MotionAction::PointerUp => Some(event::TouchPhase::Ended),
                    MotionAction::Move => Some(event::TouchPhase::Moved),
                    MotionAction::Cancel => Some(event::TouchPhase::Cancelled),
                    _ => {
                        None // TODO mouse events
                    },
                };
                if let Some(phase) = phase {
                    let pointers: Box<dyn Iterator<Item = android_activity::input::Pointer<'_>>> =
                        match phase {
                            event::TouchPhase::Started | event::TouchPhase::Ended => {
                                Box::new(std::iter::once(
                                    motion_event.pointer_at_index(motion_event.pointer_index()),
                                ))
                            },
                            event::TouchPhase::Moved | event::TouchPhase::Cancelled => {
                                Box::new(motion_event.pointers())
                            },
                        };

                    for pointer in pointers {
                        let (x, y) = match (phase, lifted) {
                            (event::TouchPhase::Ended, Some(shown)) => shown,
                            _ => (pointer.x(), pointer.y()),
                        };
                        let location = PhysicalPosition { x: x as _, y: y as _ };
                        trace!(
                            "Input event {device_id:?}, {phase:?}, loc={location:?}, \
                             pointer={pointer:?}"
                        );
                        let event = event::Event::WindowEvent {
                            window_id,
                            event: event::WindowEvent::Touch(event::Touch {
                                device_id,
                                phase,
                                location,
                                id: pointer.pointer_id() as u64,
                                force: Some(Force::Normalized(pointer.pressure() as f64)),
                            }),
                        };
                        callback(event, self.window_target());
                    }
                }
            },
            InputEvent::KeyEvent(key) => {
                match key.key_code() {
                    // Flag keys related to volume as unhandled. While winit does not have a way for
                    // applications to configure what keys to flag as handled,
                    // this appears to be a good default until winit
                    // can be configured.
                    Keycode::VolumeUp | Keycode::VolumeDown | Keycode::VolumeMute
                        if self.ignore_volume_keys =>
                    {
                        input_status = InputStatus::Unhandled
                    },
                    keycode => {
                        let state = match key.action() {
                            KeyAction::Down => event::ElementState::Pressed,
                            KeyAction::Up => event::ElementState::Released,
                            _ => event::ElementState::Released,
                        };

                        let key_char = keycodes::character_map_and_combine_key(
                            android_app,
                            key,
                            &mut self.combining_accent,
                        );

                        let logical_key = keycodes::to_logical(key_char, keycode);
                        let text = if state == event::ElementState::Pressed {
                            logical_key.to_text().map(smol_str::SmolStr::new)
                        } else {
                            None
                        };

                        let event = event::Event::WindowEvent {
                            window_id: window::WindowId(WindowId),
                            event: event::WindowEvent::KeyboardInput {
                                device_id: event::DeviceId(DeviceId(key.device_id())),
                                event: event::KeyEvent {
                                    state,
                                    physical_key: keycodes::to_physical_key(keycode),
                                    logical_key,
                                    location: keycodes::to_location(keycode),
                                    repeat: key.repeat_count() > 0,
                                    text,
                                    platform_specific: KeyEventExtra {},
                                },
                                is_synthetic: false,
                            },
                        };
                        callback(event, self.window_target());
                    },
                }
            },
            InputEvent::TextEvent(state) => self.handle_text_event(state, callback),
            InputEvent::TextAction(action) => {
                let (keycode, key) = match action {
                    TextInputAction::None => return input_status,
                    TextInputAction::Next => (Keycode::Tab, NamedKey::Tab),
                    _ => (Keycode::Enter, NamedKey::Enter),
                };
                // The keyboard ends its composition after the action, if at all.
                let mut edits = self.ime_resets();
                edits.extend(IME.lock().unwrap().commit_preedit());
                let window_id = window::WindowId(WindowId);
                for event in ime_events(edits).into_iter().chain(key_taps(keycode, key)) {
                    callback(event::Event::WindowEvent { window_id, event }, self.window_target());
                }
            },
            _ => {
                warn!("Unknown android_activity input event {event:?}")
            },
        }

        input_status
    }

    fn resampling(&self) -> bool {
        let app = match TOUCH_RESAMPLING.load(Ordering::Relaxed) {
            0 => None,
            said => Some(said == 2),
        };
        resampling(self.forced_resampling, app)
    }

    fn resamples(&self, motion: &MotionEvent<'_>) -> bool {
        self.vsync.is_some()
            && self.resampling()
            && motion.action() == MotionAction::Move
            && is_touchscreen(motion.source().into())
            && motion
                .pointers()
                .all(|pointer| matches!(pointer.tool_type(), ToolType::Finger | ToolType::Unknown))
    }

    /// Tells the app where the fingers are in the frame about to be drawn. Returns whether that is
    /// news to it.
    fn tell_frame_moves<F>(&mut self, callback: &mut F) -> bool
    where
        F: FnMut(event::Event<T>, &RootAEL),
    {
        let Some(vsync) = &self.vsync else { return false };
        let place = match vsync.frame_nanos() {
            Some(vsync) => self.resampler.frame(vsync),
            None => self.resampler.newest(),
        };
        if self.resampler.holds() {
            vsync.ask();
        }
        self.tell_move(place, callback)
    }

    fn tell_move<F>(&self, place: Option<Sample>, callback: &mut F) -> bool
    where
        F: FnMut(event::Event<T>, &RootAEL),
    {
        let Some(Sample { device, time, fingers }) = place else { return false };
        TOUCH_TIME.store(time, Ordering::Relaxed);
        if let Some(vsync) = &self.vsync {
            vsync.tells_move();
        }
        for Finger { id, x, y, pressure } in fingers {
            let event = event::Event::WindowEvent {
                window_id: window::WindowId(WindowId),
                event: event::WindowEvent::Touch(event::Touch {
                    device_id: event::DeviceId(DeviceId(device)),
                    phase: event::TouchPhase::Moved,
                    location: PhysicalPosition { x: x as _, y: y as _ },
                    id: id as u64,
                    force: Some(Force::Normalized(pressure as f64)),
                }),
            };
            callback(event, self.window_target());
        }
        true
    }

    /// Tells a tap from the other touches, for [`ReopenOnTap`].
    fn follow_tap(&mut self, app: &AndroidApp, motion: &MotionEvent<'_>) {
        let finger = motion.pointer_at_index(0);
        match motion.action() {
            MotionAction::Down => self.reopen_on_tap.down(finger.x(), finger.y()),
            MotionAction::Move => {
                let slop = SLOP * app.config().density().unwrap_or(160) as f32 / 160.0;
                self.reopen_on_tap.moved(finger.x(), finger.y(), slop);
            },
            MotionAction::Up => self
                .reopen_on_tap
                .lifted(|| KEYBOARD_WANTED.load(Ordering::Relaxed) && !insets::keyboard_shown(app)),
            _ => self.reopen_on_tap.lost(),
        }
    }

    /// Forgets the soft keyboard's text if the window cleared it since.
    fn ime_resets(&mut self) -> Vec<ime::ImeEdit> {
        IME.lock().unwrap().catch_up(IME_RESETS.load(Ordering::Relaxed))
    }

    /// Turns the soft keyboard's text state into IME events.
    fn handle_text_event<F>(&mut self, state: &TextInputState, callback: &mut F)
    where
        F: FnMut(event::Event<T>, &RootAEL),
    {
        let mut edits = self.ime_resets();
        if !IME_DISABLED.load(Ordering::Relaxed) {
            let compose = state.compose_region.map(|span| (span.start, span.end));
            let selection = (state.selection.start, state.selection.end);
            edits.extend(IME.lock().unwrap().update_with_selection(
                &state.text,
                selection,
                compose,
            ));
        }
        debug!("soft keyboard text {state:?}: {edits:?}");

        let window_id = window::WindowId(WindowId);
        for event in ime_events(edits) {
            callback(event::Event::WindowEvent { window_id, event }, self.window_target());
        }
    }

    pub fn run<F>(mut self, event_handler: F) -> Result<(), EventLoopError>
    where
        F: FnMut(event::Event<T>, &event_loop::ActiveEventLoop),
    {
        self.run_on_demand(event_handler)
    }

    pub fn run_on_demand<F>(&mut self, mut event_handler: F) -> Result<(), EventLoopError>
    where
        F: FnMut(event::Event<T>, &event_loop::ActiveEventLoop),
    {
        loop {
            match self.pump_events(None, &mut event_handler) {
                PumpStatus::Exit(0) => {
                    break Ok(());
                },
                PumpStatus::Exit(code) => {
                    break Err(EventLoopError::ExitFailure(code));
                },
                _ => {
                    continue;
                },
            }
        }
    }

    pub fn pump_events<F>(&mut self, timeout: Option<Duration>, mut callback: F) -> PumpStatus
    where
        F: FnMut(event::Event<T>, &RootAEL),
    {
        if !self.loop_running {
            self.loop_running = true;

            // Reset the internal state for the loop as we start running to
            // ensure consistent behaviour in case the loop runs and exits more
            // than once
            self.pending_redraw = false;
            self.pending_resize = false;
            self.cause = StartCause::Init;

            // run the initial loop iteration
            self.single_iteration(None, &mut callback);
        }

        // Consider the possibility that the `StartCause::Init` iteration could
        // request to Exit
        if !self.exiting() {
            self.poll_events_with_timeout(timeout, &mut callback);
        }
        if self.exiting() {
            self.loop_running = false;

            callback(event::Event::LoopExiting, self.window_target());

            PumpStatus::Exit(0)
        } else {
            PumpStatus::Continue
        }
    }

    fn poll_events_with_timeout<F>(&mut self, mut timeout: Option<Duration>, mut callback: F)
    where
        F: FnMut(event::Event<T>, &RootAEL),
    {
        let start = Instant::now();

        self.pending_redraw |= self.redraw_flag.get_and_reset();

        timeout =
            if self.running && (self.pending_redraw || self.user_events_receiver.has_incoming()) {
                // If we already have work to do then we don't want to block on the next poll
                Some(Duration::ZERO)
            } else {
                let control_flow_timeout = match self.control_flow() {
                    ControlFlow::Wait => None,
                    ControlFlow::Poll => Some(Duration::ZERO),
                    ControlFlow::WaitUntil(wait_deadline) => {
                        Some(wait_deadline.saturating_duration_since(start))
                    },
                };

                min_timeout(control_flow_timeout, timeout)
            };

        let app = self.android_app.clone(); // Don't borrow self as part of poll expression
        app.poll_events(timeout, |poll_event| {
            let mut main_event = None;

            match poll_event {
                android_activity::PollEvent::Wake => {
                    // In the X11 backend it's noted that too many false-positive wake ups
                    // would cause the event loop to run continuously. They handle this by
                    // re-checking for pending events (assuming they cover all
                    // valid reasons for a wake up).
                    //
                    // For now, user_events and redraw_requests are the only reasons to expect
                    // a wake up here so we can ignore the wake up if there are no events/requests.
                    // We also ignore wake ups while suspended.
                    self.pending_redraw |= self.redraw_flag.get_and_reset();
                    if !self.running
                        || (!self.pending_redraw && !self.user_events_receiver.has_incoming())
                    {
                        return;
                    }
                },
                android_activity::PollEvent::Timeout => {},
                android_activity::PollEvent::Main(event) => {
                    main_event = Some(event);
                },
                unknown_event => {
                    warn!("Unknown poll event {unknown_event:?} (ignored)");
                },
            }

            self.cause = match self.control_flow() {
                ControlFlow::Poll => StartCause::Poll,
                ControlFlow::Wait => StartCause::WaitCancelled { start, requested_resume: None },
                ControlFlow::WaitUntil(deadline) => {
                    if Instant::now() < deadline {
                        StartCause::WaitCancelled { start, requested_resume: Some(deadline) }
                    } else {
                        StartCause::ResumeTimeReached { start, requested_resume: deadline }
                    }
                },
            };

            self.single_iteration(main_event, &mut callback);
        });
    }

    pub fn window_target(&self) -> &event_loop::ActiveEventLoop {
        &self.window_target
    }

    pub fn create_proxy(&self) -> EventLoopProxy<T> {
        EventLoopProxy {
            user_events_sender: self.user_events_sender.clone(),
            waker: self.android_app.create_waker(),
        }
    }

    fn control_flow(&self) -> ControlFlow {
        self.window_target.p.control_flow()
    }

    fn exiting(&self) -> bool {
        self.window_target.p.exiting()
    }
}

pub struct EventLoopProxy<T: 'static> {
    user_events_sender: mpsc::Sender<T>,
    waker: AndroidAppWaker,
}

impl<T: 'static> Clone for EventLoopProxy<T> {
    fn clone(&self) -> Self {
        EventLoopProxy {
            user_events_sender: self.user_events_sender.clone(),
            waker: self.waker.clone(),
        }
    }
}

impl<T> EventLoopProxy<T> {
    pub fn send_event(&self, event: T) -> Result<(), event_loop::EventLoopClosed<T>> {
        self.user_events_sender.send(event).map_err(|err| event_loop::EventLoopClosed(err.0))?;
        self.waker.wake();
        Ok(())
    }
}

pub struct ActiveEventLoop {
    pub(crate) app: AndroidApp,
    control_flow: Cell<ControlFlow>,
    exit: Cell<bool>,
    redraw_requester: RedrawRequester,
}

impl ActiveEventLoop {
    pub fn primary_monitor(&self) -> Option<MonitorHandle> {
        Some(MonitorHandle::new(self.app.clone()))
    }

    pub fn create_custom_cursor(&self, source: CustomCursorSource) -> CustomCursor {
        let _ = source.inner;
        CustomCursor { inner: PlatformCustomCursor }
    }

    pub fn available_monitors(&self) -> VecDeque<MonitorHandle> {
        let mut v = VecDeque::with_capacity(1);
        v.push_back(MonitorHandle::new(self.app.clone()));
        v
    }

    #[inline]
    pub fn listen_device_events(&self, _allowed: DeviceEvents) {}

    #[cfg(feature = "rwh_05")]
    #[inline]
    pub fn raw_display_handle_rwh_05(&self) -> rwh_05::RawDisplayHandle {
        rwh_05::RawDisplayHandle::Android(rwh_05::AndroidDisplayHandle::empty())
    }

    #[inline]
    pub fn system_theme(&self) -> Option<Theme> {
        system_theme(&self.app)
    }

    #[cfg(feature = "rwh_06")]
    #[inline]
    pub fn raw_display_handle_rwh_06(
        &self,
    ) -> Result<rwh_06::RawDisplayHandle, rwh_06::HandleError> {
        Ok(rwh_06::RawDisplayHandle::Android(rwh_06::AndroidDisplayHandle::new()))
    }

    pub(crate) fn set_control_flow(&self, control_flow: ControlFlow) {
        self.control_flow.set(control_flow)
    }

    pub(crate) fn control_flow(&self) -> ControlFlow {
        self.control_flow.get()
    }

    pub(crate) fn exit(&self) {
        self.exit.set(true)
    }

    pub(crate) fn clear_exit(&self) {
        self.exit.set(false)
    }

    pub(crate) fn exiting(&self) -> bool {
        self.exit.get()
    }

    pub(crate) fn owned_display_handle(&self) -> OwnedDisplayHandle {
        OwnedDisplayHandle
    }
}

#[derive(Clone)]
pub(crate) struct OwnedDisplayHandle;

impl OwnedDisplayHandle {
    #[cfg(feature = "rwh_05")]
    #[inline]
    pub fn raw_display_handle_rwh_05(&self) -> rwh_05::RawDisplayHandle {
        rwh_05::AndroidDisplayHandle::empty().into()
    }

    #[cfg(feature = "rwh_06")]
    #[inline]
    pub fn raw_display_handle_rwh_06(
        &self,
    ) -> Result<rwh_06::RawDisplayHandle, rwh_06::HandleError> {
        Ok(rwh_06::AndroidDisplayHandle::new().into())
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct WindowId;

impl WindowId {
    pub const fn dummy() -> Self {
        WindowId
    }
}

impl From<WindowId> for u64 {
    fn from(_: WindowId) -> Self {
        0
    }
}

impl From<u64> for WindowId {
    fn from(_: u64) -> Self {
        Self
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct DeviceId(i32);

impl DeviceId {
    pub const fn dummy() -> Self {
        DeviceId(0)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PlatformSpecificWindowAttributes;

pub(crate) struct Window {
    app: AndroidApp,
    redraw_requester: RedrawRequester,
    /// The purpose the keyboard has, since a new one restarts its input.
    ime_purpose: Mutex<ImePurpose>,
}

impl Window {
    pub(crate) fn new(
        el: &ActiveEventLoop,
        _window_attrs: window::WindowAttributes,
    ) -> Result<Self, error::OsError> {
        // FIXME this ignores requested window attributes

        Ok(Self {
            app: el.app.clone(),
            redraw_requester: el.redraw_requester.clone(),
            ime_purpose: Mutex::new(ImePurpose::Normal),
        })
    }

    pub(crate) fn maybe_queue_on_main(&self, f: impl FnOnce(&Self) + Send + 'static) {
        f(self)
    }

    pub(crate) fn maybe_wait_on_main<R: Send>(&self, f: impl FnOnce(&Self) -> R + Send) -> R {
        f(self)
    }

    pub fn id(&self) -> WindowId {
        WindowId
    }

    pub fn primary_monitor(&self) -> Option<MonitorHandle> {
        Some(MonitorHandle::new(self.app.clone()))
    }

    pub fn available_monitors(&self) -> VecDeque<MonitorHandle> {
        let mut v = VecDeque::with_capacity(1);
        v.push_back(MonitorHandle::new(self.app.clone()));
        v
    }

    pub fn current_monitor(&self) -> Option<MonitorHandle> {
        Some(MonitorHandle::new(self.app.clone()))
    }

    pub fn scale_factor(&self) -> f64 {
        MonitorHandle::new(self.app.clone()).scale_factor()
    }

    pub fn request_redraw(&self) {
        self.redraw_requester.request_redraw()
    }

    pub fn pre_present_notify(&self) {}

    pub fn frame_queued(&self) {
        if let Some(vsync) = &self.redraw_requester.vsync {
            vsync.frame_queued();
        }
    }

    pub fn frame_time(&self) -> Option<std::time::Instant> {
        self.redraw_requester.vsync.as_ref().and_then(VsyncHandle::frame_time)
    }

    pub fn inner_position(&self) -> Result<PhysicalPosition<i32>, error::NotSupportedError> {
        Err(error::NotSupportedError::new())
    }

    pub fn outer_position(&self) -> Result<PhysicalPosition<i32>, error::NotSupportedError> {
        Err(error::NotSupportedError::new())
    }

    pub fn set_outer_position(&self, _position: Position) {
        // no effect
    }

    pub fn inner_size(&self) -> PhysicalSize<u32> {
        self.outer_size()
    }

    pub fn request_inner_size(&self, _size: Size) -> Option<PhysicalSize<u32>> {
        Some(self.inner_size())
    }

    pub fn outer_size(&self) -> PhysicalSize<u32> {
        MonitorHandle::new(self.app.clone()).size()
    }

    pub fn set_min_inner_size(&self, _: Option<Size>) {}

    pub fn set_max_inner_size(&self, _: Option<Size>) {}

    pub fn resize_increments(&self) -> Option<PhysicalSize<u32>> {
        None
    }

    pub fn set_resize_increments(&self, _increments: Option<Size>) {}

    pub fn set_title(&self, _title: &str) {}

    pub fn set_transparent(&self, _transparent: bool) {}

    pub fn set_blur(&self, _blur: bool) {}

    pub fn set_visible(&self, _visibility: bool) {}

    pub fn is_visible(&self) -> Option<bool> {
        None
    }

    pub fn set_resizable(&self, _resizeable: bool) {}

    pub fn is_resizable(&self) -> bool {
        false
    }

    pub fn set_enabled_buttons(&self, _buttons: WindowButtons) {}

    pub fn enabled_buttons(&self) -> WindowButtons {
        WindowButtons::all()
    }

    pub fn set_minimized(&self, _minimized: bool) {}

    pub fn is_minimized(&self) -> Option<bool> {
        None
    }

    pub fn set_maximized(&self, _maximized: bool) {}

    pub fn is_maximized(&self) -> bool {
        false
    }

    pub fn set_fullscreen(&self, _monitor: Option<Fullscreen>) {
        warn!("Cannot set fullscreen on Android");
    }

    pub fn fullscreen(&self) -> Option<Fullscreen> {
        None
    }

    pub fn set_decorations(&self, _decorations: bool) {}

    pub fn is_decorated(&self) -> bool {
        true
    }

    pub fn set_window_level(&self, _level: WindowLevel) {}

    pub fn set_window_icon(&self, _window_icon: Option<crate::icon::Icon>) {}

    pub fn set_ime_cursor_area(&self, _position: Position, _size: Size) {}

    pub fn set_ime_allowed(&self, allowed: bool) {
        // Explicit flags: an implicit hide leaves a keyboard the user opened on screen.
        IME_DISABLED.store(!allowed, Ordering::Relaxed);
        KEYBOARD_WANTED.store(allowed, Ordering::Relaxed);
        if allowed {
            if !KEYBOARD_STAYS_AWAY.load(Ordering::Relaxed) {
                self.app.show_soft_input(false);
            }
        } else {
            self.app.hide_soft_input(false);
            // The next input starts empty. The keyboard applies this later on its own thread
            // and drops keys it took in between, so it is only done while no input takes text.
            self.app.set_text_input_state(TextInputState {
                text: String::new(),
                selection: TextSpan { start: 0, end: 0 },
                compose_region: None,
            });
            IME_RESETS.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn set_ime_purpose(&self, purpose: ImePurpose) {
        if std::mem::replace(&mut *self.ime_purpose.lock().unwrap(), purpose) == purpose {
            return;
        }
        let text = InputType::TYPE_CLASS_TEXT;
        let number = InputType::TYPE_CLASS_NUMBER;
        let input_type = match purpose {
            ImePurpose::Password => text | InputType::TYPE_TEXT_VARIATION_PASSWORD,
            ImePurpose::Terminal => text | InputType::TYPE_TEXT_FLAG_NO_SUGGESTIONS,
            ImePurpose::Email => text | InputType::TYPE_TEXT_VARIATION_EMAIL_ADDRESS,
            ImePurpose::Url => text | InputType::TYPE_TEXT_VARIATION_URI,
            ImePurpose::Number => {
                number | InputType::TYPE_NUMBER_FLAG_SIGNED | InputType::TYPE_NUMBER_FLAG_DECIMAL
            },
            ImePurpose::Digits => number,
            ImePurpose::Phone => InputType::TYPE_CLASS_PHONE,
            _ => text,
        };
        // GameActivity's own default, which the keyboard opened with before.
        let mut options = ImeOptions::IME_FLAG_NO_FULLSCREEN;
        options.set_action(TextInputAction::Done);
        self.app.set_ime_editor_info(input_type, TextInputAction::Done, options);
    }

    pub fn set_ime_surrounding_text(&self, surrounding: Option<crate::window::ImeSurroundingText>) {
        let Some(surrounding) = surrounding else { return };
        if IME_DISABLED.load(Ordering::Relaxed) {
            return;
        }
        let field = ime::Field {
            text: surrounding.text,
            cursor: surrounding.cursor,
            anchor: surrounding.anchor,
        };
        // Only text the app changed itself goes to the keyboard, which then predicts from it.
        let mut ime = IME.lock().unwrap();
        ime.see_resets(IME_RESETS.load(Ordering::Relaxed));
        if let Some((text, (start, end))) = ime.surrounding(field) {
            self.app.set_text_input_state(TextInputState {
                text,
                selection: TextSpan { start, end },
                compose_region: None,
            });
        }
    }

    pub fn focus_window(&self) {}

    pub fn request_user_attention(&self, _request_type: Option<window::UserAttentionType>) {}

    pub fn set_cursor(&self, _: Cursor) {}

    pub fn set_cursor_position(&self, _: Position) -> Result<(), error::ExternalError> {
        Err(error::ExternalError::NotSupported(error::NotSupportedError::new()))
    }

    pub fn set_cursor_grab(&self, _: CursorGrabMode) -> Result<(), error::ExternalError> {
        Err(error::ExternalError::NotSupported(error::NotSupportedError::new()))
    }

    pub fn set_cursor_visible(&self, _: bool) {}

    pub fn drag_window(&self) -> Result<(), error::ExternalError> {
        Err(error::ExternalError::NotSupported(error::NotSupportedError::new()))
    }

    pub fn drag_resize_window(
        &self,
        _direction: ResizeDirection,
    ) -> Result<(), error::ExternalError> {
        Err(error::ExternalError::NotSupported(error::NotSupportedError::new()))
    }

    #[inline]
    pub fn show_window_menu(&self, _position: Position) {}

    pub fn set_cursor_hittest(&self, _hittest: bool) -> Result<(), error::ExternalError> {
        Err(error::ExternalError::NotSupported(error::NotSupportedError::new()))
    }

    #[cfg(feature = "rwh_04")]
    pub fn raw_window_handle_rwh_04(&self) -> rwh_04::RawWindowHandle {
        use rwh_04::HasRawWindowHandle;

        if let Some(native_window) = self.app.native_window().as_ref() {
            native_window.raw_window_handle()
        } else {
            panic!(
                "Cannot get the native window, it's null and will always be null before \
                 Event::Resumed and after Event::Suspended. Make sure you only call this function \
                 between those events."
            );
        }
    }

    #[cfg(feature = "rwh_05")]
    pub fn raw_window_handle_rwh_05(&self) -> rwh_05::RawWindowHandle {
        use rwh_05::HasRawWindowHandle;

        if let Some(native_window) = self.app.native_window().as_ref() {
            native_window.raw_window_handle()
        } else {
            panic!(
                "Cannot get the native window, it's null and will always be null before \
                 Event::Resumed and after Event::Suspended. Make sure you only call this function \
                 between those events."
            );
        }
    }

    #[cfg(feature = "rwh_05")]
    pub fn raw_display_handle_rwh_05(&self) -> rwh_05::RawDisplayHandle {
        rwh_05::RawDisplayHandle::Android(rwh_05::AndroidDisplayHandle::empty())
    }

    #[cfg(feature = "rwh_06")]
    // Allow the usage of HasRawWindowHandle inside this function
    #[allow(deprecated)]
    pub fn raw_window_handle_rwh_06(&self) -> Result<rwh_06::RawWindowHandle, rwh_06::HandleError> {
        use rwh_06::HasRawWindowHandle;

        if let Some(native_window) = self.app.native_window().as_ref() {
            native_window.raw_window_handle()
        } else {
            tracing::error!(
                "Cannot get the native window, it's null and will always be null before \
                 Event::Resumed and after Event::Suspended. Make sure you only call this function \
                 between those events."
            );
            Err(rwh_06::HandleError::Unavailable)
        }
    }

    #[cfg(feature = "rwh_06")]
    pub fn raw_display_handle_rwh_06(
        &self,
    ) -> Result<rwh_06::RawDisplayHandle, rwh_06::HandleError> {
        Ok(rwh_06::RawDisplayHandle::Android(rwh_06::AndroidDisplayHandle::new()))
    }

    pub fn config(&self) -> ConfigurationRef {
        self.app.config()
    }

    pub fn content_rect(&self) -> Rect {
        self.app.content_rect()
    }

    pub fn safe_area(&self) -> crate::platform::android::Insets {
        insets::read(&self.app).unwrap_or_default()
    }

    pub fn set_theme(&self, _theme: Option<Theme>) {}

    pub fn theme(&self) -> Option<Theme> {
        system_theme(&self.app)
    }

    pub fn set_content_protected(&self, _protected: bool) {}

    pub fn has_focus(&self) -> bool {
        HAS_FOCUS.load(Ordering::Relaxed)
    }

    pub fn title(&self) -> String {
        String::new()
    }

    pub fn reset_dead_keys(&self) {}
}

#[derive(Default, Clone, Debug)]
pub struct OsError;

use std::fmt::{self, Display, Formatter};
impl Display for OsError {
    fn fmt(&self, fmt: &mut Formatter<'_>) -> Result<(), fmt::Error> {
        write!(fmt, "Android OS Error")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MonitorHandle {
    app: AndroidApp,
}
impl PartialOrd for MonitorHandle {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for MonitorHandle {
    fn cmp(&self, _other: &Self) -> std::cmp::Ordering {
        std::cmp::Ordering::Equal
    }
}

impl MonitorHandle {
    pub(crate) fn new(app: AndroidApp) -> Self {
        Self { app }
    }

    pub fn name(&self) -> Option<String> {
        Some("Android Device".to_owned())
    }

    pub fn size(&self) -> PhysicalSize<u32> {
        if let Some(native_window) = self.app.native_window() {
            PhysicalSize::new(native_window.width() as _, native_window.height() as _)
        } else {
            PhysicalSize::new(0, 0)
        }
    }

    pub fn position(&self) -> PhysicalPosition<i32> {
        (0, 0).into()
    }

    pub fn scale_factor(&self) -> f64 {
        self.app.config().density().map(|dpi| dpi as f64 / 160.0).unwrap_or(1.0)
    }

    pub fn refresh_rate_millihertz(&self) -> Option<u32> {
        // FIXME no way to get real refresh rate for now.
        None
    }

    pub fn video_modes(&self) -> impl Iterator<Item = VideoModeHandle> {
        let size = self.size().into();
        // FIXME this is not the real refresh rate
        // (it is guaranteed to support 32 bit color though)
        std::iter::once(VideoModeHandle {
            size,
            bit_depth: 32,
            refresh_rate_millihertz: 60000,
            monitor: self.clone(),
        })
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct VideoModeHandle {
    size: (u32, u32),
    bit_depth: u16,
    refresh_rate_millihertz: u32,
    monitor: MonitorHandle,
}

impl VideoModeHandle {
    pub fn size(&self) -> PhysicalSize<u32> {
        self.size.into()
    }

    pub fn bit_depth(&self) -> u16 {
        self.bit_depth
    }

    pub fn refresh_rate_millihertz(&self) -> u32 {
        self.refresh_rate_millihertz
    }

    pub fn monitor(&self) -> MonitorHandle {
        self.monitor.clone()
    }
}

/// The window events for soft keyboard edits.
fn ime_events(edits: Vec<ime::ImeEdit>) -> Vec<event::WindowEvent> {
    let mut events = Vec::new();
    for edit in edits {
        match edit {
            ime::ImeEdit::Delete { before, after } => {
                events.push(event::WindowEvent::Ime(event::Ime::DeleteSurrounding {
                    before_bytes: before,
                    after_bytes: after,
                }))
            },
            ime::ImeEdit::Select { cursor, anchor } => {
                events.push(event::WindowEvent::Ime(event::Ime::Select { cursor, anchor }))
            },
            ime::ImeEdit::Commit(text) => {
                events.push(event::WindowEvent::Ime(event::Ime::Commit(text)))
            },
            ime::ImeEdit::Preedit(text, cursor) => {
                events.push(event::WindowEvent::Ime(event::Ime::Preedit(text, cursor)))
            },
        }
    }
    events
}

/// A press and release of `key`, for what the soft keyboard sends as text edits or actions.
fn key_taps(keycode: Keycode, key: NamedKey) -> impl Iterator<Item = event::WindowEvent> {
    [event::ElementState::Pressed, event::ElementState::Released].into_iter().map(move |state| {
        event::WindowEvent::KeyboardInput {
            device_id: event::DeviceId(DeviceId(0)),
            event: event::KeyEvent {
                state,
                physical_key: keycodes::to_physical_key(keycode),
                logical_key: Key::Named(key),
                location: KeyLocation::Standard,
                repeat: false,
                text: None,
                platform_specific: KeyEventExtra {},
            },
            // Only key events made up on focus changes are synthetic, and apps drop those.
            is_synthetic: false,
        }
    })
}
