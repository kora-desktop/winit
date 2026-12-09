//! Paces `RedrawRequested` with a `CADisplayLink`, so frames start on the display's vsync and at
//! its full rate. On ProMotion iPhones the rate goes above 60 Hz only when the app's Info.plist
//! sets `CADisableMinimumFrameDurationOnPhone`.
use std::cell::Cell;
use std::time::{Duration, Instant};

use core_foundation::runloop::kCFRunLoopCommonModes;
use objc2::encode::{Encode, Encoding};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject};
use objc2::{
    class, declare_class, msg_send, msg_send_id, mutability, sel, ClassType, DeclaredClass,
};
use objc2_foundation::{MainThreadMarker, NSInteger};
use objc2_ui_kit::UIScreen;

use super::vsync_policy::{self, VsyncPolicy};
use super::{app_state, signpost};

macro_rules! debug {
    ($($arg:tt)*) => {
        tracing::debug!(target: "winit::ios::display_link", $($arg)*)
    };
}

#[link(name = "QuartzCore", kind = "framework")]
extern "C" {
    fn CACurrentMediaTime() -> f64;
}

#[repr(C)]
struct FrameRateRange {
    minimum: f32,
    maximum: f32,
    preferred: f32,
}

unsafe impl Encode for FrameRateRange {
    const ENCODING: Encoding =
        Encoding::Struct("CAFrameRateRange", &[f32::ENCODING, f32::ENCODING, f32::ENCODING]);
}

declare_class!(
    struct Target;

    unsafe impl ClassType for Target {
        type Super = NSObject;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "WinitDisplayLinkTarget";
    }

    impl DeclaredClass for Target {}

    unsafe impl Target {
        #[method(tick:)]
        fn tick(&self, link: &AnyObject) {
            let timestamp: f64 = unsafe { msg_send![link, timestamp] };
            let target: f64 = unsafe { msg_send![link, targetTimestamp] };
            // `duration` is the top rate; the real frame period is the span to the target.
            let period = target - timestamp;
            signpost::mark_with(|| {
                let now = unsafe { CACurrentMediaTime() };
                // How long this vsync's frame has until its deadline, and the frame period.
                format!(
                    "vsync lead={} period={}",
                    ((target - now) * 1e6).round(),
                    (period * 1e6).round()
                )
            });
            app_state::display_link_fired(MainThreadMarker::from(self), timestamp, period);
        }
    }
);

pub(crate) struct DisplayLink {
    link: Retained<AnyObject>,
    _target: Retained<Target>,
    /// The first vsync timestamp and the number of vsyncs since the link last resumed.
    run: Cell<Option<(f64, u32)>>,
    last: Cell<f64>,
    /// A finger is on the screen: the link keeps running, as Flutter's touch rate correction
    /// does, so UIKit delivers touches at the display's rate and a frame never waits for a
    /// paused link to resume. Also counts the vsyncs in a row with nothing to draw.
    policy: Cell<VsyncPolicy>,
    /// Vsyncs run ahead of a due frame since the run-up began, and the last interval between two.
    preroll: Cell<Option<(u32, f64)>>,
}

/// Whether the link keeps running while touched and for the spare idle vsyncs; on unless the
/// environment sets `WINIT_IOS_TOUCH_VSYNC=0`, which pauses on the first idle vsync as before.
fn touch_vsync() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(
        || !matches!(std::env::var_os("WINIT_IOS_TOUCH_VSYNC"), Some(value) if value == "0"),
    )
}

/// How long before a frame scheduled with `ControlFlow::WaitUntil` the link resumes:
/// `WINIT_IOS_PREROLL_MS`, 100 ms unless set; `0` turns the run-up off.
pub(crate) fn preroll_lead() -> Duration {
    static LEAD: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *LEAD.get_or_init(|| {
        vsync_policy::preroll_lead(std::env::var("WINIT_IOS_PREROLL_MS").ok().as_deref())
    })
}

/// Whether a vsync with no new touch from a finger that is down gets one resampled, so a touch
/// source that skips samples still asks for a frame every vsync: on unless
/// `WINIT_IOS_TOUCH_RESAMPLE=0`.
pub(crate) fn touch_resample() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        vsync_policy::touch_resample(std::env::var("WINIT_IOS_TOUCH_RESAMPLE").ok().as_deref())
    })
}

/// Whether the run-up also redraws the windows that drew last, with `WINIT_IOS_PREROLL_DRAW=1`,
/// for when a running link alone does not raise the screen's rate. Off by default.
pub(crate) fn preroll_draws() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(
        || matches!(std::env::var_os("WINIT_IOS_PREROLL_DRAW"), Some(value) if value == "1"),
    )
}

impl DisplayLink {
    pub(crate) fn new(mtm: MainThreadMarker) -> Self {
        let target: Retained<Target> = unsafe { msg_send_id![mtm.alloc::<Target>(), init] };
        let link: Retained<AnyObject> = unsafe {
            msg_send_id![class!(CADisplayLink), displayLinkWithTarget: &*target, selector: sel!(tick:)]
        };

        #[allow(deprecated)]
        let max: NSInteger = UIScreen::mainScreen(mtm).maximumFramesPerSecond();
        let max = max.max(60) as f32;
        let has_range: Bool =
            unsafe { msg_send![&link, respondsToSelector: sel!(setPreferredFrameRateRange:)] };
        if has_range.as_bool() {
            let range = FrameRateRange { minimum: max, maximum: max, preferred: max };
            let () = unsafe { msg_send![&link, setPreferredFrameRateRange: range] };
            let set: FrameRateRange = unsafe { msg_send![&link, preferredFrameRateRange] };
            debug!(
                "preferredFrameRateRange {} to {}, preferred {}, screen maximum {max}",
                set.minimum, set.maximum, set.preferred
            );
        } else {
            let () = unsafe { msg_send![&link, setPreferredFramesPerSecond: max as NSInteger] };
            debug!("preferredFramesPerSecond {max}, screen maximum {max}");
        }

        unsafe {
            let run_loop: *mut AnyObject = msg_send![class!(NSRunLoop), mainRunLoop];
            let mode = kCFRunLoopCommonModes as *const AnyObject;
            let () = msg_send![&link, addToRunLoop: run_loop, forMode: mode];
        }

        Self {
            link,
            _target: target,
            run: Cell::new(None),
            last: Cell::new(0.0),
            policy: Cell::new(VsyncPolicy::default()),
            preroll: Cell::new(None),
        }
    }

    pub(crate) fn tick(&self, timestamp: f64) {
        let (first, ticks) = self.run.get().unwrap_or((timestamp, 0));
        self.run.set(Some((first, ticks + 1)));
        self.note_preroll_end(Instant::now());
        if let Some((vsyncs, _)) = self.preroll.get() {
            let interval = if ticks > 0 { timestamp - self.last.get() } else { 0.0 };
            self.preroll.set(Some((vsyncs + 1, interval)));
        }
        self.last.set(timestamp);
    }

    /// A vsync passed with nothing to draw; pauses the link unless it should keep running.
    pub(crate) fn idle(&self) {
        let now = Instant::now();
        let mut policy = self.policy.get();
        let pause = policy.idle(touch_vsync(), now);
        self.policy.set(policy);
        if pause {
            self.set_paused(true);
        }
    }

    /// Runs the link from now until a frame due at `until`, so a ProMotion screen has sped up
    /// by the time the frame comes; `None` stops holding it.
    pub(crate) fn set_preroll(&self, until: Option<Instant>) {
        let mut policy = self.policy.get();
        policy.set_preroll(until);
        self.policy.set(policy);
        if until.is_some() {
            if self.preroll.get().is_none() {
                self.preroll.set(Some((0, 0.0)));
            }
            let due = until
                .map_or(Duration::ZERO, |at| at.saturating_duration_since(Instant::now()))
                .as_micros();
            self.set_link_paused(false, || format!("link preroll {due}"));
        } else {
            self.note_preroll_end(Instant::now());
        }
    }

    /// Whether the link runs ahead of a frame still to come.
    pub(crate) fn prerolling(&self, now: Instant) -> bool {
        self.policy.get().prerolling(now)
    }

    /// Logs how many vsyncs a finished run-up took and the last interval, which is the screen's
    /// rate by then.
    fn note_preroll_end(&self, now: Instant) {
        if self.prerolling(now) {
            return;
        }
        if let Some((vsyncs, interval)) = self.preroll.take() {
            debug!("ran {vsyncs} vsyncs ahead of a due frame, last {:.2} ms apart", interval * 1e3);
        }
    }

    /// Keeps the link running while `held`, from the touches UIKit hands the view.
    pub(crate) fn set_held(&self, held: bool) {
        if !touch_vsync() {
            return;
        }
        let mut policy = self.policy.get();
        policy.set_held(held);
        self.policy.set(policy);
        if held {
            self.set_paused(false);
        }
    }

    pub(crate) fn set_paused(&self, paused: bool) {
        self.set_link_paused(paused, || "link resumed".to_owned());
    }

    /// Pauses or resumes the link; `resumed` names the mark for a resume.
    fn set_link_paused(&self, paused: bool, resumed: impl FnOnce() -> String) {
        let mut policy = self.policy.get();
        policy.reset_idle();
        self.policy.set(policy);
        if paused {
            if let Some((first, ticks)) = self.run.take() {
                // The vsync that found nothing to draw ends the run, so it does not count.
                let seconds = self.last.get() - first;
                debug!("paused after {} vsyncs in {seconds:.3} s", ticks.saturating_sub(1));
            }
        }
        signpost::mark_with(|| {
            let was: Bool = unsafe { msg_send![&self.link, isPaused] };
            match (was.as_bool(), paused) {
                (false, true) => "link paused".to_owned(),
                (true, false) => resumed(),
                _ => String::new(),
            }
        });
        let () = unsafe { msg_send![&self.link, setPaused: Bool::new(paused)] };
    }
}

impl Drop for DisplayLink {
    fn drop(&mut self) {
        let () = unsafe { msg_send![&self.link, invalidate] };
    }
}
