use std::cell::Cell;

use block2::RcBlock;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{declare_class, msg_send, msg_send_id, mutability, ClassType, DeclaredClass};
use objc2_foundation::{MainThreadMarker, NSObject, NSString};
use objc2_ui_kit::{
    UIDevice, UIInterfaceOrientationMask, UIRectEdge, UIResponder, UIStatusBarStyle,
    UIUserInterfaceIdiom, UIView, UIViewController,
};
use tracing::warn;

use super::app_state::{self};
use crate::platform::ios::{ScreenEdge, StatusBarStyle, ValidOrientations};
use crate::window::WindowAttributes;

pub struct ViewControllerState {
    prefers_status_bar_hidden: Cell<bool>,
    preferred_status_bar_style: Cell<UIStatusBarStyle>,
    prefers_home_indicator_auto_hidden: Cell<bool>,
    supported_orientations: Cell<UIInterfaceOrientationMask>,
    preferred_screen_edges_deferring_system_gestures: Cell<UIRectEdge>,
}

declare_class!(
    pub(crate) struct WinitViewController;

    unsafe impl ClassType for WinitViewController {
        #[inherits(UIResponder, NSObject)]
        type Super = UIViewController;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "WinitUIViewController";
    }

    impl DeclaredClass for WinitViewController {
        type Ivars = ViewControllerState;
    }

    unsafe impl WinitViewController {
        #[method(shouldAutorotate)]
        fn should_autorotate(&self) -> bool {
            true
        }

        #[method(prefersStatusBarHidden)]
        fn prefers_status_bar_hidden(&self) -> bool {
            self.ivars().prefers_status_bar_hidden.get()
        }

        #[method(preferredStatusBarStyle)]
        fn preferred_status_bar_style(&self) -> UIStatusBarStyle {
            self.ivars().preferred_status_bar_style.get()
        }

        #[method(prefersHomeIndicatorAutoHidden)]
        fn prefers_home_indicator_auto_hidden(&self) -> bool {
            self.ivars().prefers_home_indicator_auto_hidden.get()
        }

        #[method(supportedInterfaceOrientations)]
        fn supported_orientations(&self) -> UIInterfaceOrientationMask {
            self.ivars().supported_orientations.get()
        }

        #[method(preferredScreenEdgesDeferringSystemGestures)]
        fn preferred_screen_edges_deferring_system_gestures(&self) -> UIRectEdge {
            self.ivars()
                .preferred_screen_edges_deferring_system_gestures
                .get()
        }
    }
);

impl WinitViewController {
    pub(crate) fn set_prefers_status_bar_hidden(&self, val: bool) {
        self.ivars().prefers_status_bar_hidden.set(val);
        self.setNeedsStatusBarAppearanceUpdate();
    }

    pub(crate) fn set_preferred_status_bar_style(&self, val: StatusBarStyle) {
        let val = match val {
            StatusBarStyle::Default => UIStatusBarStyle::Default,
            StatusBarStyle::LightContent => UIStatusBarStyle::LightContent,
            StatusBarStyle::DarkContent => UIStatusBarStyle::DarkContent,
        };
        self.ivars().preferred_status_bar_style.set(val);
        self.setNeedsStatusBarAppearanceUpdate();
    }

    pub(crate) fn set_prefers_home_indicator_auto_hidden(&self, val: bool) {
        self.ivars().prefers_home_indicator_auto_hidden.set(val);
        let os_capabilities = app_state::os_capabilities();
        if os_capabilities.home_indicator_hidden {
            self.setNeedsUpdateOfHomeIndicatorAutoHidden();
        } else {
            os_capabilities.home_indicator_hidden_err_msg("ignoring")
        }
    }

    pub(crate) fn set_preferred_screen_edges_deferring_system_gestures(&self, val: ScreenEdge) {
        let val = {
            assert_eq!(val.bits() & !ScreenEdge::ALL.bits(), 0, "invalid `ScreenEdge`");
            UIRectEdge(val.bits().into())
        };
        self.ivars().preferred_screen_edges_deferring_system_gestures.set(val);
        let os_capabilities = app_state::os_capabilities();
        if os_capabilities.defer_system_gestures {
            self.setNeedsUpdateOfScreenEdgesDeferringSystemGestures();
        } else {
            os_capabilities.defer_system_gestures_err_msg("ignoring")
        }
    }

    pub(crate) fn set_supported_interface_orientations(
        &self,
        mtm: MainThreadMarker,
        valid_orientations: ValidOrientations,
    ) {
        let mask = match (valid_orientations, UIDevice::currentDevice(mtm).userInterfaceIdiom()) {
            (ValidOrientations::LandscapeAndPortrait, UIUserInterfaceIdiom::Phone) => {
                UIInterfaceOrientationMask::AllButUpsideDown
            },
            (ValidOrientations::LandscapeAndPortrait, _) => UIInterfaceOrientationMask::All,
            (ValidOrientations::Landscape, _) => UIInterfaceOrientationMask::Landscape,
            (ValidOrientations::Portrait, UIUserInterfaceIdiom::Phone) => {
                UIInterfaceOrientationMask::Portrait
            },
            (ValidOrientations::Portrait, _) => {
                UIInterfaceOrientationMask::Portrait
                    | UIInterfaceOrientationMask::PortraitUpsideDown
            },
        };
        self.ivars().supported_orientations.set(mask);
        self.apply_supported_orientations(mtm, mask);
    }

    /// Makes UIKit read the supported orientations again and turn the screen to one of them now.
    ///
    /// `attemptRotationToDeviceOrientation` only turns to the way the phone is held, so a phone
    /// held upright would stay in portrait after the app asked for landscape. From iOS 16 the
    /// window scene can be asked to turn.
    fn apply_supported_orientations(
        &self,
        mtm: MainThreadMarker,
        mask: UIInterfaceOrientationMask,
    ) {
        if !app_state::os_capabilities().request_geometry_update {
            #[allow(deprecated)]
            UIViewController::attemptRotationToDeviceOrientation(mtm);
            return;
        }
        // SAFETY: the selector takes no arguments and answers nothing; it exists from iOS 16.
        unsafe {
            let _: () = msg_send![self, setNeedsUpdateOfSupportedInterfaceOrientations];
        }
        // Before the window is on a scene (the first call, while the window is built) UIKit
        // reads the orientations when the scene shows it.
        // SAFETY: `windowScene` is a plain getter on a live window.
        let Some(scene) = self
            .view()
            .and_then(|view| view.window())
            .and_then(|window| unsafe { window.windowScene() })
        else {
            return;
        };
        let Some(class) = AnyClass::get("UIWindowSceneGeometryPreferencesIOS") else {
            return;
        };
        let handler = RcBlock::new(|error: *mut AnyObject| {
            if error.is_null() {
                return;
            }
            // SAFETY: UIKit passes a live NSError, and `localizedDescription` answers an NSString.
            let description: Option<Retained<NSString>> =
                unsafe { msg_send_id![&*error, localizedDescription] };
            warn!("UIKit refused the orientation change: {description:?}");
        });
        // SAFETY: `initWithInterfaceOrientations:` takes the mask and answers the preferences;
        // `requestGeometryUpdateWithPreferences:errorHandler:` takes them and a block that
        // gets an NSError. Both exist from iOS 16.
        unsafe {
            let allocated: Allocated<AnyObject> = msg_send_id![class, alloc];
            let preferences: Option<Retained<AnyObject>> =
                msg_send_id![allocated, initWithInterfaceOrientations: mask];
            let Some(preferences) = preferences else {
                return;
            };
            let _: () = msg_send![
                &*scene,
                requestGeometryUpdateWithPreferences: &*preferences,
                errorHandler: &*handler
            ];
        }
    }

    pub(crate) fn new(
        mtm: MainThreadMarker,
        window_attributes: &WindowAttributes,
        view: &UIView,
    ) -> Retained<Self> {
        // These are set properly below, we just to set them to something in the meantime.
        let this = mtm.alloc().set_ivars(ViewControllerState {
            prefers_status_bar_hidden: Cell::new(false),
            preferred_status_bar_style: Cell::new(UIStatusBarStyle::Default),
            prefers_home_indicator_auto_hidden: Cell::new(false),
            supported_orientations: Cell::new(UIInterfaceOrientationMask::All),
            preferred_screen_edges_deferring_system_gestures: Cell::new(UIRectEdge::empty()),
        });
        let this: Retained<Self> = unsafe { msg_send_id![super(this), init] };

        this.set_prefers_status_bar_hidden(
            window_attributes.platform_specific.prefers_status_bar_hidden,
        );

        this.set_preferred_status_bar_style(
            window_attributes.platform_specific.preferred_status_bar_style,
        );

        this.set_supported_interface_orientations(
            mtm,
            window_attributes.platform_specific.valid_orientations,
        );

        this.set_prefers_home_indicator_auto_hidden(
            window_attributes.platform_specific.prefers_home_indicator_hidden,
        );

        this.set_preferred_screen_edges_deferring_system_gestures(
            window_attributes.platform_specific.preferred_screen_edges_deferring_system_gestures,
        );

        this.setView(Some(view));

        this
    }
}

/// Sets the valid orientations of the winit view controller at `ptr`. False when the pointer is
/// not one, or the call is not on the main thread.
///
/// # Safety
///
/// `ptr` must point to a live Objective-C object.
pub(crate) unsafe fn set_valid_orientations_at(
    ptr: *mut std::ffi::c_void,
    valid_orientations: ValidOrientations,
) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    // SAFETY: the caller promises a live object.
    let object: &AnyObject = unsafe { &*ptr.cast() };
    // SAFETY: `isKindOfClass:` takes a class and answers a BOOL.
    let ours: bool = unsafe { msg_send![object, isKindOfClass: WinitViewController::class()] };
    if !ours {
        return false;
    }
    // SAFETY: the check above found the object's class.
    let controller: &WinitViewController = unsafe { &*ptr.cast() };
    controller.set_supported_interface_orientations(mtm, valid_orientations);
    true
}
