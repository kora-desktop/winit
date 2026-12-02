use std::ptr::NonNull;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2_foundation::{NSNotification, NSNotificationCenter, NSNotificationName, NSObject};

/// Observers that are removed from the default center when dropped.
pub struct Observers(pub Vec<Retained<NSObject>>);

impl Drop for Observers {
    fn drop(&mut self) {
        let center = unsafe { NSNotificationCenter::defaultCenter() };
        for observer in &self.0 {
            // SAFETY: each token came from this center's `addObserverForName:...`.
            unsafe { center.removeObserver(observer) };
        }
    }
}

/// Observe the given notification.
///
/// This is used in Winit as an alternative to declaring an application delegate, as we want to
/// give the user full control over those.
pub fn create_observer(
    center: &NSNotificationCenter,
    name: &NSNotificationName,
    handler: impl Fn(&NSNotification) + 'static,
) -> Retained<NSObject> {
    let block = RcBlock::new(move |notification: NonNull<NSNotification>| {
        handler(unsafe { notification.as_ref() });
    });
    unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(name),
            None, // No sender filter
            None, // No queue, run on posting thread (i.e. main thread)
            &block,
        )
    }
}
