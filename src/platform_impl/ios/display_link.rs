//! Paces `RedrawRequested` with a `CADisplayLink`, so frames start on the display's vsync and at
//! its full rate. On ProMotion iPhones the rate goes above 60 Hz only when the app's Info.plist
//! sets `CADisableMinimumFrameDurationOnPhone`.
use std::cell::Cell;

use core_foundation::runloop::kCFRunLoopCommonModes;
use objc2::encode::{Encode, Encoding};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject};
use objc2::{
    class, declare_class, msg_send, msg_send_id, mutability, sel, ClassType, DeclaredClass,
};
use objc2_foundation::{MainThreadMarker, NSInteger};
use objc2_ui_kit::UIScreen;

use super::app_state;

macro_rules! debug {
    ($($arg:tt)*) => {
        tracing::debug!(target: "winit::ios::display_link", $($arg)*)
    };
}

#[link(name = "QuartzCore", kind = "framework")]
extern "C" {}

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
            app_state::display_link_fired(MainThreadMarker::from(self), timestamp);
        }
    }
);

pub(crate) struct DisplayLink {
    link: Retained<AnyObject>,
    _target: Retained<Target>,
    /// The first vsync timestamp and the number of vsyncs since the link last resumed.
    run: Cell<Option<(f64, u32)>>,
    last: Cell<f64>,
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

        Self { link, _target: target, run: Cell::new(None), last: Cell::new(0.0) }
    }

    pub(crate) fn tick(&self, timestamp: f64) {
        let (first, ticks) = self.run.get().unwrap_or((timestamp, 0));
        self.run.set(Some((first, ticks + 1)));
        self.last.set(timestamp);
    }

    pub(crate) fn set_paused(&self, paused: bool) {
        if paused {
            if let Some((first, ticks)) = self.run.take() {
                // The vsync that found nothing to draw ends the run, so it does not count.
                let seconds = self.last.get() - first;
                debug!("paused after {} vsyncs in {seconds:.3} s", ticks.saturating_sub(1));
            }
        }
        let () = unsafe { msg_send![&self.link, setPaused: Bool::new(paused)] };
    }
}

impl Drop for DisplayLink {
    fn drop(&mut self) {
        let () = unsafe { msg_send![&self.link, invalidate] };
    }
}
