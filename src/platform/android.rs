//! # Android
//!
//! The Android backend builds on (and exposes types from) the [`ndk`](https://docs.rs/ndk/) crate.
//!
//! Native Android applications need some form of "glue" crate that is responsible
//! for defining the main entry point for your Rust application as well as tracking
//! various life-cycle events and synchronizing with the main JVM thread.
//!
//! Winit uses the [android-activity](https://docs.rs/android-activity/) as a
//! glue crate (prior to `0.28` it used
//! [ndk-glue](https://github.com/rust-windowing/android-ndk-rs/tree/master/ndk-glue)).
//!
//! The version of the glue crate that your application depends on _must_ match the
//! version that Winit depends on because the glue crate is responsible for your
//! application's main entry point. If Cargo resolves multiple versions, they will
//! clash.
//!
//! `winit` glue compatibility table:
//!
//! | winit |       ndk-glue               |
//! | :---: | :--------------------------: |
//! | 0.30  | `android-activity = "0.6"`   |
//! | 0.29  | `android-activity = "0.5"`   |
//! | 0.28  | `android-activity = "0.4"`   |
//! | 0.27  | `ndk-glue = "0.7"`           |
//! | 0.26  | `ndk-glue = "0.5"`           |
//! | 0.25  | `ndk-glue = "0.3"`           |
//! | 0.24  | `ndk-glue = "0.2"`           |
//!
//! The recommended way to avoid a conflict with the glue version is to avoid explicitly
//! depending on the `android-activity` crate, and instead consume the API that
//! is re-exported by Winit under `winit::platform::android::activity::*`
//!
//! Running on an Android device needs a dynamic system library. Add this to Cargo.toml:
//!
//! ```toml
//! [lib]
//! name = "main"
//! crate-type = ["cdylib"]
//! ```
//!
//! All Android applications are based on an `Activity` subclass, and the
//! `android-activity` crate is designed to support different choices for this base
//! class. Your application _must_ specify the base class it needs via a feature flag:
//!
//! | Base Class       | Feature Flag      |  Notes  |
//! | :--------------: | :---------------: | :-----: |
//! | `NativeActivity` | `android-native-activity` | Built-in to Android - it is possible to use without compiling any Java or Kotlin code. Java or Kotlin code may be needed to subclass `NativeActivity` to access some platform features. It does not derive from the [`AndroidAppCompat`] base class.|
//! | [`GameActivity`] | `android-game-activity`   | Derives from [`AndroidAppCompat`], a defacto standard `Activity` base class that helps support a wider range of Android versions. Requires a build system that can compile Java or Kotlin and fetch Android dependencies from a [Maven repository][agdk_jetpack] (or link with an embedded [release][agdk_releases] of [`GameActivity`]) |
//!
//! [`GameActivity`]: https://developer.android.com/games/agdk/game-activity
//! [`GameTextInput`]: https://developer.android.com/games/agdk/add-support-for-text-input
//! [`AndroidAppCompat`]: https://developer.android.com/reference/androidx/appcompat/app/AppCompatActivity
//! [agdk_jetpack]: https://developer.android.com/jetpack/androidx/releases/games
//! [agdk_releases]: https://developer.android.com/games/agdk/download#agdk-libraries
//! [Gradle]: https://developer.android.com/studio/build
//!
//! For more details, refer to these `android-activity` [example applications](https://github.com/rust-mobile/android-activity/tree/main/examples).
//!
//! ## Converting from `ndk-glue` to `android-activity`
//!
//! If your application is currently based on `NativeActivity` via the `ndk-glue` crate and building
//! with `cargo apk`, then the minimal changes would be:
//! 1. Remove `ndk-glue` from your `Cargo.toml`
//! 2. Enable the `"android-native-activity"` feature for Winit: `winit = { version = "0.30.13",
//!    features = [ "android-native-activity" ] }`
//! 3. Add an `android_main` entrypoint (as above), instead of using the '`[ndk_glue::main]` proc
//!    macro from `ndk-macros` (optionally add a dependency on `android_logger` and initialize
//!    logging as above).
//! 4. Pass a clone of the `AndroidApp` that your application receives to Winit when building your
//!    event loop (as shown above).

use crate::event_loop::{ActiveEventLoop, EventLoop, EventLoopBuilder};
use crate::window::{Window, WindowAttributes};

use self::activity::{AndroidApp, ConfigurationRef, Rect};

/// Additional methods on [`EventLoop`] that are specific to Android.
pub trait EventLoopExtAndroid {
    /// Get the [`AndroidApp`] which was used to create this event loop.
    fn android_app(&self) -> &AndroidApp;
}

impl<T> EventLoopExtAndroid for EventLoop<T> {
    fn android_app(&self) -> &AndroidApp {
        &self.event_loop.android_app
    }
}

/// Additional methods on [`ActiveEventLoop`] that are specific to Android.
pub trait ActiveEventLoopExtAndroid {
    /// Get the [`AndroidApp`] which was used to create this event loop.
    fn android_app(&self) -> &AndroidApp;
}

/// Lets the window ask for the display's fastest refresh rate while a finger is down and for five
/// seconds after, on Android 11 and later. On by default.
///
/// Turn it off while the app sets a rate itself, such as a video's. A rate the window asks for now
/// ends within a moment.
pub fn set_fast_while_touched(allowed: bool) {
    #[cfg(android_platform)]
    crate::platform_impl::FAST_WHILE_TOUCHED.store(allowed, std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(android_platform))]
    let _ = allowed;
}

/// Places a moving finger where it was 5 ms before the vsync of each frame, as Android does for
/// its own views, instead of wherever its newest move has it when the frame begins. What follows
/// the finger then moves evenly, for up to a few milliseconds more delay. Off by default.
///
/// While on, and while the app answers moves by asking for redraws, [`WindowEvent::Touch`] moves
/// come once a frame, right before its [`WindowEvent::RedrawRequested`]. Turn it off while the app
/// needs each move as soon as the panel reads it, such as to draw ink or to send it elsewhere.
///
/// It is for an activity whose view asks for unbuffered input (`View.requestUnbufferedDispatch`);
/// Android resamples the moves itself otherwise. A speed read from these moves takes their times
/// from [`touch_time`].
///
/// For comparing, `setprop debug.winit.resample 0` keeps it off, and `1` turns it on in an app
/// that does not call this, both read at start.
///
/// [`WindowEvent::Touch`]: crate::event::WindowEvent::Touch
/// [`WindowEvent::RedrawRequested`]: crate::event::WindowEvent::RedrawRequested
pub fn set_touch_resampling(on: bool) {
    #[cfg(android_platform)]
    crate::platform_impl::set_touch_resampling(on);
    #[cfg(not(android_platform))]
    let _ = on;
}

/// While touch resampling is on, the time the place of the fingers in the newest
/// [`WindowEvent::Touch`] stands for; `None` while it is off.
///
/// A move placed for a frame comes once a frame, a few milliseconds after its time, and one that
/// comes as the finger lifts or another one touches comes at once: a speed read from when the app
/// hears of them is wrong by as much.
///
/// [`WindowEvent::Touch`]: crate::event::WindowEvent::Touch
pub fn touch_time() -> Option<std::time::Instant> {
    #[cfg(android_platform)]
    return crate::platform_impl::touch_time();
    #[cfg(not(android_platform))]
    None
}

/// Additional methods on [`Window`] that are specific to Android.
pub trait WindowExtAndroid {
    fn content_rect(&self) -> Rect;

    fn config(&self) -> ConfigurationRef;

    /// The window's edges that system bars, display cutouts and the soft keyboard cover,
    /// in physical pixels. A change arrives as [`WindowEvent::Resized`].
    ///
    /// [`WindowEvent::Resized`]: crate::event::WindowEvent::Resized
    fn safe_area(&self) -> Insets;

    /// Tells winit that the app just queued a frame for the display, from whatever thread
    /// presents it: call it right after the present call returns, as with a renderer that
    /// presents on its own thread after [`WindowEvent::RedrawRequested`] ends. Before API 33,
    /// redraw pacing (`debug.winit.drawnow`, default) needs it to tell whether the frame of the
    /// vsync after one drawn at once would reach the display with it. Cheap, and never blocks.
    ///
    /// [`WindowEvent::RedrawRequested`]: crate::event::WindowEvent::RedrawRequested
    fn frame_queued(&self);

    /// The time of the display vsync that the current redraw follows, for placing what moves:
    /// these are a refresh apart, while redraws begin up to a few milliseconds after them.
    /// `None` when no vsync was behind the redraw: the first after a rest, which is drawn at
    /// once, and every redraw where the system has no choreographer (before API 29).
    fn frame_time(&self) -> Option<std::time::Instant>;

    /// The refreshes the display offered at the vsync behind the redraw being drawn (or last
    /// drawn), from Android's frame timeline (API 33), for telling the display which refresh a
    /// frame is for. A vsync that comes while a redraw is drawn does not change them until the
    /// next redraw. `None` for a redraw drawn at once (no vsync is behind it), before API 33 and
    /// with pacing off. Read [`FrameTimelines::frame_time`] to tell how old they are.
    fn frame_timelines(&self) -> Option<FrameTimelines>;

    /// The next vsync draws nothing: a redraw asked for waits for the vsync after it. For an app
    /// that shows a frame a refresh later than its vsync's timelines give it (as when the frame
    /// before it was late): the next frame would be shown a refresh late too, and so would every
    /// frame after it, while the app draws on every vsync. Skipping one vsync brings frames back
    /// to their own refresh without leaving one without a new frame. A skip asked more than a
    /// period before the next vsync is dropped. Does nothing with pacing off.
    fn skip_next_vsync(&self);
}

/// A display refresh that a frame can be shown at, from Android's frame timeline. Times are
/// `CLOCK_MONOTONIC` nanoseconds, the clock of `VK_GOOGLE_display_timing` and
/// `eglPresentationTimeANDROID`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameTimeline {
    /// The choreographer's id of the vsync this refresh belongs to.
    pub vsync_id: i64,
    /// When a frame for this refresh is expected to be on the display.
    pub expected_presentation_time: i64,
    /// When a frame must reach the compositor to be shown at this refresh.
    pub deadline: i64,
}

/// The frame timelines of one vsync, earliest refresh first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameTimelines {
    frame_time: i64,
    preferred: usize,
    len: usize,
    timelines: [FrameTimeline; FrameTimelines::CAPACITY],
}

impl FrameTimelines {
    /// The most timelines kept: Android offers up to 7.
    pub const CAPACITY: usize = 8;

    /// Keeps the first [`Self::CAPACITY`] of `timelines`.
    pub fn new(
        frame_time: i64,
        preferred: usize,
        timelines: impl IntoIterator<Item = FrameTimeline>,
    ) -> Self {
        let mut this = Self { frame_time, preferred, ..Self::default() };
        for timeline in timelines.into_iter().take(Self::CAPACITY) {
            this.timelines[this.len] = timeline;
            this.len += 1;
        }
        this
    }

    /// The vsync's time, in `CLOCK_MONOTONIC` nanoseconds.
    pub fn frame_time(&self) -> i64 {
        self.frame_time
    }

    /// The refreshes, earliest first.
    pub fn timelines(&self) -> &[FrameTimeline] {
        &self.timelines[..self.len]
    }

    /// The refresh the system expects a frame begun at this vsync to make.
    pub fn preferred(&self) -> Option<FrameTimeline> {
        self.timelines().get(self.preferred).copied()
    }
}

/// Distances from each edge of a window, in physical pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Insets {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

impl WindowExtAndroid for Window {
    fn safe_area(&self) -> Insets {
        self.window.safe_area()
    }

    fn content_rect(&self) -> Rect {
        self.window.content_rect()
    }

    fn config(&self) -> ConfigurationRef {
        self.window.config()
    }

    fn frame_queued(&self) {
        self.window.frame_queued()
    }

    fn frame_time(&self) -> Option<std::time::Instant> {
        self.window.frame_time()
    }

    fn frame_timelines(&self) -> Option<FrameTimelines> {
        self.window.frame_timelines()
    }

    fn skip_next_vsync(&self) {
        self.window.skip_next_vsync()
    }
}

impl ActiveEventLoopExtAndroid for ActiveEventLoop {
    fn android_app(&self) -> &AndroidApp {
        &self.p.app
    }
}

/// Additional methods on [`WindowAttributes`] that are specific to Android.
pub trait WindowAttributesExtAndroid {}

impl WindowAttributesExtAndroid for WindowAttributes {}

pub trait EventLoopBuilderExtAndroid {
    /// Associates the [`AndroidApp`] that was passed to `android_main()` with the event loop
    ///
    /// This must be called on Android since the [`AndroidApp`] is not global state.
    fn with_android_app(&mut self, app: AndroidApp) -> &mut Self;

    /// Calling this will mark the volume keys to be manually handled by the application
    ///
    /// Default is to let the operating system handle the volume keys
    fn handle_volume_keys(&mut self) -> &mut Self;
}

impl<T> EventLoopBuilderExtAndroid for EventLoopBuilder<T> {
    fn with_android_app(&mut self, app: AndroidApp) -> &mut Self {
        self.platform_specific.android_app = Some(app);
        self
    }

    fn handle_volume_keys(&mut self) -> &mut Self {
        self.platform_specific.ignore_volume_keys = false;
        self
    }
}

/// Re-export of the `android_activity` API
///
/// Winit re-exports the `android_activity` API for convenience so that most
/// applications can rely on the Winit crate to resolve the required version of
/// `android_activity` and avoid any chance of a conflict between Winit and the
/// application crate.
///
/// Unlike most libraries there can only be a single implementation
/// of the `android_activity` glue crate linked with an application because
/// it is responsible for the application's `android_main()` entry point.
///
/// Since Winit depends on a specific version of `android_activity` the simplest
/// way to avoid creating a conflict is for applications to avoid explicitly
/// depending on the `android_activity` crate, and instead consume the API that
/// is re-exported by Winit.
///
/// For compatibility applications should then import the [`AndroidApp`] type for
/// their `android_main(app: AndroidApp)` function like:
/// ```rust
/// #[cfg(target_os = "android")]
/// use winit::platform::android::activity::AndroidApp;
/// ```
pub mod activity {
    // We enable the `"native-activity"` feature just so that we can build the
    // docs, but it'll be very confusing for users to see the docs with that
    // feature enabled, so we avoid inlining it so that they're forced to view
    // it on the crate's own docs.rs page.
    #[doc(no_inline)]
    #[cfg(android_platform)]
    pub use android_activity::*;

    #[cfg(not(android_platform))]
    #[doc(hidden)]
    pub struct Rect;
    #[cfg(not(android_platform))]
    #[doc(hidden)]
    pub struct ConfigurationRef;
    #[cfg(not(android_platform))]
    #[doc(hidden)]
    pub struct AndroidApp;
}
