//! The phone's light or dark mode.
//!
//! It is read from the window's scene. The window's own traits are the app's when it sets
//! `overrideUserInterfaceStyle`, so they tell nothing of the phone.

use std::cell::Cell;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{msg_send, msg_send_id, ClassType};
use objc2_foundation::{MainThreadMarker, NSArray, NSInteger, NSObjectProtocol};
use objc2_ui_kit::{UIApplication, UIApplicationState, UIScreen, UITraitCollection, UIWindowScene};

use super::app_state;
use crate::event::WindowEvent;
use crate::window::Theme;

thread_local! {
    /// The theme the app was last told or asked for. Main thread only.
    static TOLD: Cell<Option<Theme>> = const { Cell::new(None) };
}

/// What the app gets when it asks.
pub(super) fn current(mtm: MainThreadMarker) -> Option<Theme> {
    let theme = read(mtm);
    TOLD.with(|told| told.set(theme));
    theme
}

/// Tells the windows of a theme they were not told yet. In the background iOS turns the app light
/// and dark for its pictures in the app switcher, so nothing is told there: `returning` is for the
/// way back, when the app still counts as in the background.
pub(super) fn tell(mtm: MainThreadMarker, returning: bool) {
    let application = UIApplication::sharedApplication(mtm);
    // SAFETY: a plain getter on the main thread.
    let state = unsafe { application.applicationState() };
    if !returning && state == UIApplicationState::Background {
        return;
    }
    let theme = read(mtm);
    let Some(theme) = theme.filter(|_| TOLD.with(Cell::get) != theme) else {
        return;
    };
    TOLD.with(|told| told.set(Some(theme)));
    app_state::send_event_to_all_windows(&application, &WindowEvent::ThemeChanged(theme));
}

/// Hears of each change of `scene`'s mode, from iOS 17. Before it, a change shows when the app
/// comes back to the front, as after Control Center or Settings.
pub(super) fn watch(scene: &UIWindowScene) {
    let Some(style) = AnyClass::get("UITraitUserInterfaceStyle") else {
        return;
    };
    // SAFETY: a class is an object, and lives as long as the app.
    let style = unsafe { &*(style as *const AnyClass).cast::<AnyObject>() };
    let handler = RcBlock::new(|_scene: *mut AnyObject, _before: *mut AnyObject| {
        if let Some(mtm) = MainThreadMarker::new() {
            tell(mtm, false);
        }
    });
    // SAFETY: `registerForTraitChanges:withHandler:` takes an array of trait classes and a block
    // that gets the scene and its old traits. The scene keeps both. It exists from iOS 17, as the
    // class above does.
    unsafe {
        let traits: Retained<AnyObject> =
            msg_send_id![NSArray::<AnyObject>::class(), arrayWithObject: style];
        let _: Option<Retained<AnyObject>> =
            msg_send_id![scene, registerForTraitChanges: &*traits, withHandler: &*handler];
    }
}

fn read(mtm: MainThreadMarker) -> Option<Theme> {
    let scene = app_state::os_capabilities()
        .scenes
        .then(|| unsafe { UIApplication::sharedApplication(mtm).connectedScenes() })
        .and_then(|scenes| {
            let scene = scenes.iter().find(|scene| scene.isKindOfClass(UIWindowScene::class()))?;
            // SAFETY: a window scene has traits.
            unsafe { msg_send_id![scene, traitCollection] }
        });
    // Before the first scene is connected, the screen's.
    #[allow(deprecated)]
    let traits: Retained<UITraitCollection> = scene.unwrap_or_else(|| {
        let screen = UIScreen::mainScreen(mtm);
        // SAFETY: a plain getter on a live screen.
        unsafe { msg_send_id![&screen, traitCollection] }
    });
    // SAFETY: a plain getter, from iOS 12.
    let style: NSInteger = unsafe { msg_send![&traits, userInterfaceStyle] };
    match style {
        1 => Some(Theme::Light),
        2 => Some(Theme::Dark),
        _ => None,
    }
}
