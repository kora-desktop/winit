//! Reads the window insets from the activity through JNI; android-activity has no API for them.
use android_activity::AndroidApp;
use jni::errors::Result;
use jni::objects::{JObject, JValue};
use jni::strings::JNIStr;
use jni::{jni_sig, jni_str, Env, JavaVM};

use crate::platform::android::Insets;

pub(crate) fn read(app: &AndroidApp) -> Option<Insets> {
    with_activity(app, query)
}

/// Whether the soft keyboard is on screen. Before Android 11 the system does not say, which
/// counts as hidden: showing a keyboard that is already there changes nothing to see.
pub(crate) fn keyboard_shown(app: &AndroidApp) -> bool {
    keyboard(app).unwrap_or(false)
}

/// Whether the soft keyboard is on screen, where the system says.
pub(crate) fn keyboard(app: &AndroidApp) -> Option<bool> {
    with_activity(app, |env, activity, sdk| {
        let insets = root_insets(env, activity)?;
        if sdk < 30 || insets.is_null() {
            return Ok(None);
        }
        let types = jni_str!("android/view/WindowInsets$Type");
        let ime = env.call_static_method(types, jni_str!("ime"), jni_sig!("()I"), &[])?.i()?;
        env.call_method(&insets, jni_str!("isVisible"), jni_sig!("(I)Z"), &[JValue::Int(ime)])?
            .z()
            .map(Some)
    })
    .flatten()
}

fn with_activity<R>(
    app: &AndroidApp,
    ask: impl FnOnce(&mut Env<'_>, &JObject<'_>, i32) -> Result<R>,
) -> Option<R> {
    // SAFETY: android-activity keeps the VM alive while `app` exists.
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
    let activity = app.activity_as_ptr() as jni::sys::jobject;
    let sdk = app.config().sdk_version();

    // A Java exception comes back as an error, already caught.
    vm.attach_current_thread(|env| -> Result<R> {
        // SAFETY: a global reference android-activity owns and keeps alive with `app`; a cast
        // never deletes it.
        let activity = unsafe { env.as_cast_raw::<JObject<'_>>(&activity)? };
        ask(env, &activity, sdk)
    })
    .ok()
}

/// The window's insets, null before its first layout.
fn root_insets<'a>(env: &mut Env<'a>, activity: &JObject<'_>) -> Result<JObject<'a>> {
    let window = env
        .call_method(activity, jni_str!("getWindow"), jni_sig!("()Landroid/view/Window;"), &[])?
        .l()?;
    let decor = env
        .call_method(&window, jni_str!("getDecorView"), jni_sig!("()Landroid/view/View;"), &[])?
        .l()?;
    env.call_method(
        &decor,
        jni_str!("getRootWindowInsets"),
        jni_sig!("()Landroid/view/WindowInsets;"),
        &[],
    )?
    .l()
}

fn query(env: &mut Env<'_>, activity: &JObject<'_>, sdk: i32) -> Result<Insets> {
    let insets = root_insets(env, activity)?;
    if insets.is_null() {
        return Ok(Insets::default());
    }

    if sdk < 30 {
        return Ok(Insets {
            left: getter(env, &insets, jni_str!("getSystemWindowInsetLeft"))?,
            top: getter(env, &insets, jni_str!("getSystemWindowInsetTop"))?,
            right: getter(env, &insets, jni_str!("getSystemWindowInsetRight"))?,
            bottom: getter(env, &insets, jni_str!("getSystemWindowInsetBottom"))?,
        });
    }

    let types = jni_str!("android/view/WindowInsets$Type");
    let mut mask = 0;
    for kind in [jni_str!("systemBars"), jni_str!("displayCutout"), jni_str!("ime")] {
        mask |= env.call_static_method(types, kind, jni_sig!("()I"), &[])?.i()?;
    }
    let edges = env
        .call_method(&insets, jni_str!("getInsets"), jni_sig!("(I)Landroid/graphics/Insets;"), &[
            JValue::Int(mask),
        ])?
        .l()?;

    Ok(Insets {
        left: field(env, &edges, jni_str!("left"))?,
        top: field(env, &edges, jni_str!("top"))?,
        right: field(env, &edges, jni_str!("right"))?,
        bottom: field(env, &edges, jni_str!("bottom"))?,
    })
}

fn getter(env: &mut Env<'_>, object: &JObject<'_>, name: &JNIStr) -> Result<u32> {
    Ok(env.call_method(object, name, jni_sig!("()I"), &[])?.i()?.max(0) as u32)
}

fn field(env: &mut Env<'_>, object: &JObject<'_>, name: &JNIStr) -> Result<u32> {
    Ok(env.get_field(object, name, jni_sig!("I"))?.i()?.max(0) as u32)
}
