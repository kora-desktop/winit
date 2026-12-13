//! Paces `RedrawRequested` with a `CADisplayLink`, so frames start on the display's vsync and at
//! its full rate. On ProMotion iPhones the rate goes above 60 Hz only when the app's Info.plist
//! sets `CADisableMinimumFrameDurationOnPhone`.
use std::cell::Cell;
use std::time::Instant;

use core_foundation::runloop::kCFRunLoopCommonModes;
use objc2::encode::{Encode, Encoding};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject};
use objc2::{
    class, declare_class, msg_send, msg_send_id, mutability, sel, ClassType, DeclaredClass,
};
use objc2_foundation::{MainThreadMarker, NSInteger};
use objc2_ui_kit::UIScreen;

use super::vsync_policy::VsyncPolicy;
use super::{app_state, signpost, vsync_policy};

macro_rules! debug {
    ($($arg:tt)*) => {
        tracing::debug!(target: "winit::ios::display_link", $($arg)*)
    };
}

#[link(name = "QuartzCore", kind = "framework")]
extern "C" {
    fn CACurrentMediaTime() -> f64;
}

/// Seconds on the clock of `CADisplayLink` and `UITouch` timestamps.
pub(crate) fn media_time() -> f64 {
    // SAFETY: reads a clock.
    unsafe { CACurrentMediaTime() }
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
            signpost::mark_with(|| {
                // `duration` is the top rate; the real frame period is the span to the target.
                let period = target - timestamp;
                let now = unsafe { CACurrentMediaTime() };
                // How long this vsync's frame has until its deadline, and the frame period.
                format!(
                    "vsync lead={} period={}",
                    ((target - now) * 1e6).round(),
                    (period * 1e6).round()
                )
            });
            app_state::display_link_fired(MainThreadMarker::from(self), timestamp, target);
        }
    }
);

pub(crate) struct DisplayLink {
    link: Retained<AnyObject>,
    _target: Retained<Target>,
    /// The first vsync timestamp and the number of vsyncs since the link last resumed.
    run: Cell<Option<(f64, u32)>>,
    last: Cell<f64>,
    /// When the frame of the last vsync reaches the screen.
    target: Cell<f64>,
    /// A finger is on the screen: the link keeps running, as Flutter's touch rate correction
    /// does, so UIKit delivers touches at the display's rate and a frame never waits for a
    /// paused link to resume. Also counts the vsyncs in a row with nothing to draw.
    policy: Cell<VsyncPolicy>,
}

/// Whether the link keeps running while touched and for the spare idle vsyncs; on unless the
/// environment sets `WINIT_IOS_TOUCH_VSYNC=0`, which pauses on the first idle vsync as before.
fn touch_vsync() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(
        || !matches!(std::env::var_os("WINIT_IOS_TOUCH_VSYNC"), Some(value) if value == "0"),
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
            target: Cell::new(0.0),
            policy: Cell::new(VsyncPolicy::default()),
        }
    }

    pub(crate) fn tick(&self, timestamp: f64, target: f64) {
        let (first, ticks) = self.run.get().unwrap_or((timestamp, 0));
        self.run.set(Some((first, ticks + 1)));
        self.last.set(timestamp);
        self.target.set(target);
    }

    /// When the frame drawn now reaches the screen; `None` once that time has passed, as when no
    /// vsync was behind it.
    pub(crate) fn frame_time(&self) -> Option<Instant> {
        // `Instant` and Core Animation count the same clock.
        Some(Instant::now() + vsync_policy::until_shown(self.target.get(), media_time())?)
    }

    /// A vsync passed with nothing to draw; pauses the link unless it should keep running.
    pub(crate) fn idle(&self) {
        let mut policy = self.policy.get();
        let pause = policy.idle(touch_vsync());
        self.policy.set(policy);
        if pause {
            self.set_paused(true);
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
                (true, false) => "link resumed".to_owned(),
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
