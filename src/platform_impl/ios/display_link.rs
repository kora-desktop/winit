//! Paces `RedrawRequested` with a `CADisplayLink`, so frames start on the display's vsync and at
//! its full rate. On ProMotion iPhones the rate goes above 60 Hz only when the app's Info.plist
//! sets `CADisableMinimumFrameDurationOnPhone`.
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
        fn tick(&self, _link: &AnyObject) {
            app_state::display_link_fired(MainThreadMarker::from(self));
        }
    }
);

pub(crate) struct DisplayLink {
    link: Retained<AnyObject>,
    _target: Retained<Target>,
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
        } else {
            let () = unsafe { msg_send![&link, setPreferredFramesPerSecond: max as NSInteger] };
        }

        unsafe {
            let run_loop: *mut AnyObject = msg_send![class!(NSRunLoop), mainRunLoop];
            let mode = kCFRunLoopCommonModes as *const AnyObject;
            let () = msg_send![&link, addToRunLoop: run_loop, forMode: mode];
        }

        Self { link, _target: target }
    }

    pub(crate) fn set_paused(&self, paused: bool) {
        let () = unsafe { msg_send![&self.link, setPaused: Bool::new(paused)] };
    }
}

impl Drop for DisplayLink {
    fn drop(&mut self) {
        let () = unsafe { msg_send![&self.link, invalidate] };
    }
}
