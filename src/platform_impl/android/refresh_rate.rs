//! Reads the display's refresh rates, and sets the window's preferred one, through JNI; the NDK
//! has no API for either.
use android_activity::AndroidApp;
use jni::errors::Result;
use jni::objects::{JObject, JObjectArray, JValue};
use jni::{jni_sig, jni_str, Env, JavaVM};

/// The fastest refresh rate the display has at its current size, in hertz.
pub(crate) fn fastest(app: &AndroidApp) -> Option<f32> {
    with_activity(app, |env, activity| {
        let (current, modes) = modes(env, activity)?;
        Ok(modes
            .iter()
            .filter(|mode| mode.size == current.size)
            .fold(current.rate, |fastest, mode| fastest.max(mode.rate)))
    })
    .ok()
    .filter(|rate| rate.is_finite() && *rate > 0.0)
}

/// Sets the refresh rate the window prefers; 0 for none.
pub(crate) fn prefer(app: &AndroidApp, rate: f32) {
    let app_on_main = app.clone();
    app.run_on_java_main_thread(Box::new(move || {
        let result =
            with_activity(&app_on_main, |env, activity| set_preferred(env, activity, rate));
        if let Err(error) = result {
            tracing::warn!("could not prefer {rate:.1} Hz: {error}");
        }
    }));
}

fn set_preferred(env: &mut Env<'_>, activity: &JObject<'_>, rate: f32) -> Result<()> {
    // Android looks for the rate at the display's default size, which an app cannot read: the
    // rate must exist at no size but the current one.
    let (current, modes) = modes(env, activity)?;
    if rate > 0.0 && modes.iter().any(|mode| mode.rate == rate && mode.size != current.size) {
        return Ok(());
    }

    let window = env
        .call_method(activity, jni_str!("getWindow"), jni_sig!("()Landroid/view/Window;"), &[])?
        .l()?;
    let attributes = env
        .call_method(
            &window,
            jni_str!("getAttributes"),
            jni_sig!("()Landroid/view/WindowManager$LayoutParams;"),
            &[],
        )?
        .l()?;
    env.set_field(
        &attributes,
        jni_str!("preferredRefreshRate"),
        jni_sig!("F"),
        JValue::Float(rate),
    )?;
    env.call_method(
        &window,
        jni_str!("setAttributes"),
        jni_sig!("(Landroid/view/WindowManager$LayoutParams;)V"),
        &[JValue::Object(&attributes)],
    )?;
    Ok(())
}

fn with_activity<T>(
    app: &AndroidApp,
    f: impl FnOnce(&mut Env<'_>, &JObject<'_>) -> Result<T>,
) -> Result<T> {
    // SAFETY: android-activity keeps the VM alive while `app` exists.
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
    let activity = app.activity_as_ptr() as jni::sys::jobject;

    // A Java exception comes back as an error, already caught.
    vm.attach_current_thread(|env| -> Result<T> {
        // SAFETY: a global reference android-activity owns and keeps alive with `app`; a cast
        // never deletes it.
        let activity = unsafe { env.as_cast_raw::<JObject<'_>>(&activity)? };
        f(env, &activity)
    })
}

struct Mode {
    size: (i32, i32),
    rate: f32,
}

/// The display's current mode, and all of them.
fn modes(env: &mut Env<'_>, activity: &JObject<'_>) -> Result<(Mode, Vec<Mode>)> {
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

    let mut all = Vec::new();
    for index in 0..modes.len(env)? {
        let mode = modes.get_element(env, index)?;
        all.push(read(env, &mode)?);
    }
    Ok((read(env, &current)?, all))
}

fn read(env: &mut Env<'_>, mode: &JObject<'_>) -> Result<Mode> {
    let width = env.call_method(mode, jni_str!("getPhysicalWidth"), jni_sig!("()I"), &[])?.i()?;
    let height = env.call_method(mode, jni_str!("getPhysicalHeight"), jni_sig!("()I"), &[])?.i()?;
    let rate = env.call_method(mode, jni_str!("getRefreshRate"), jni_sig!("()F"), &[])?.f()?;
    Ok(Mode { size: (width, height), rate })
}
