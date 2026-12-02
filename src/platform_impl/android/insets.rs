//! Reads the window insets from the activity through JNI; android-activity has no API for them.
use android_activity::AndroidApp;
use jni::objects::{JObject, JValue};
use jni::{JNIEnv, JavaVM};

use crate::platform::android::Insets;

pub(crate) fn read(app: &AndroidApp) -> Option<Insets> {
    // SAFETY: android-activity keeps the VM and the activity alive while `app` exists.
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) }.ok()?;
    let mut env = vm.attach_current_thread().ok()?;
    // SAFETY: a global reference owned by android-activity; never deleted here.
    let activity = unsafe { JObject::from_raw(app.activity_as_ptr().cast()) };

    let insets = query(&mut env, &activity, app.config().sdk_version());
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
    std::mem::forget(activity);
    insets
}

fn query(env: &mut JNIEnv<'_>, activity: &JObject<'_>, sdk: i32) -> Option<Insets> {
    let window = env.call_method(activity, "getWindow", "()Landroid/view/Window;", &[]).ok()?.l().ok()?;
    let decor = env.call_method(&window, "getDecorView", "()Landroid/view/View;", &[]).ok()?.l().ok()?;
    let insets = env
        .call_method(&decor, "getRootWindowInsets", "()Landroid/view/WindowInsets;", &[])
        .ok()?
        .l()
        .ok()?;
    if insets.is_null() {
        return None;
    }

    let int = |env: &mut JNIEnv<'_>, object: &JObject<'_>, name: &str, getter: bool| -> Option<u32> {
        let value = if getter {
            env.call_method(object, name, "()I", &[]).ok()?.i().ok()?
        } else {
            env.get_field(object, name, "I").ok()?.i().ok()?
        };
        Some(value.max(0) as u32)
    };

    if sdk < 30 {
        return Some(Insets {
            left: int(env, &insets, "getSystemWindowInsetLeft", true)?,
            top: int(env, &insets, "getSystemWindowInsetTop", true)?,
            right: int(env, &insets, "getSystemWindowInsetRight", true)?,
            bottom: int(env, &insets, "getSystemWindowInsetBottom", true)?,
        });
    }

    let mut types = 0;
    for kind in ["systemBars", "displayCutout", "ime"] {
        types |= env.call_static_method("android/view/WindowInsets$Type", kind, "()I", &[]).ok()?.i().ok()?;
    }
    let edges = env
        .call_method(&insets, "getInsets", "(I)Landroid/graphics/Insets;", &[JValue::Int(types)])
        .ok()?
        .l()
        .ok()?;

    Some(Insets {
        left: int(env, &edges, "left", false)?,
        top: int(env, &edges, "top", false)?,
        right: int(env, &edges, "right", false)?,
        bottom: int(env, &edges, "bottom", false)?,
    })
}
