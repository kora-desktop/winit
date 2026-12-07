//! Reads the display's refresh rates from the activity through JNI; the NDK has no API for them.
use android_activity::AndroidApp;
use jni::errors::Result;
use jni::objects::{JObject, JObjectArray};
use jni::{jni_sig, jni_str, Env, JavaVM};

/// The fastest refresh rate the display has at its current size, in hertz.
pub(crate) fn fastest(app: &AndroidApp) -> Option<f32> {
    // SAFETY: android-activity keeps the VM alive while `app` exists.
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
    let activity = app.activity_as_ptr() as jni::sys::jobject;

    // A Java exception comes back as an error, already caught.
    vm.attach_current_thread(|env| -> Result<f32> {
        // SAFETY: a global reference android-activity owns and keeps alive with `app`; a cast
        // never deletes it.
        let activity = unsafe { env.as_cast_raw::<JObject<'_>>(&activity)? };
        query(env, &activity)
    })
    .ok()
    .filter(|rate| rate.is_finite() && *rate > 0.0)
}

fn query(env: &mut Env<'_>, activity: &JObject<'_>) -> Result<f32> {
    let manager = env
        .call_method(
            activity,
            jni_str!("getWindowManager"),
            jni_sig!("()Landroid/view/WindowManager;"),
            &[],
        )?
        .l()?;
    let display = env
        .call_method(
            &manager,
            jni_str!("getDefaultDisplay"),
            jni_sig!("()Landroid/view/Display;"),
            &[],
        )?
        .l()?;
    let current = env
        .call_method(&display, jni_str!("getMode"), jni_sig!("()Landroid/view/Display$Mode;"), &[])?
        .l()?;
    let modes = env
        .call_method(
            &display,
            jni_str!("getSupportedModes"),
            jni_sig!("()[Landroid/view/Display$Mode;"),
            &[],
        )?
        .l()?;
    let modes = env.cast_local::<JObjectArray<'_>>(modes)?;

    let (size, mut fastest) = read(env, &current)?;
    for index in 0..modes.len(env)? {
        let mode = modes.get_element(env, index)?;
        let (other, rate) = read(env, &mode)?;
        if other == size {
            fastest = fastest.max(rate);
        }
    }
    Ok(fastest)
}

fn read(env: &mut Env<'_>, mode: &JObject<'_>) -> Result<((i32, i32), f32)> {
    let width = env.call_method(mode, jni_str!("getPhysicalWidth"), jni_sig!("()I"), &[])?.i()?;
    let height = env.call_method(mode, jni_str!("getPhysicalHeight"), jni_sig!("()I"), &[])?.i()?;
    let rate = env.call_method(mode, jni_str!("getRefreshRate"), jni_sig!("()F"), &[])?.f()?;
    Ok(((width, height), rate))
}
