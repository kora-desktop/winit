//! Pasted pictures and files. Each arrives as a file dropped on the window: a copy of the app's
//! own.
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Once;
use std::{env, fs, io};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::{msg_send, sel};
use objc2_foundation::{NSError, NSItemProvider, NSString, NSURL};
use objc2_ui_kit::UIPasteboard;

use super::view::WinitView;

/// Whether the pasteboard holds pictures or files, and no text to paste instead. Only its types
/// are read, which iOS tells nobody about.
pub(super) fn has_files() -> bool {
    !files().is_empty()
}

/// Copies what was pasted and drops it on the view's window, which may take a while for a file
/// that another app has yet to write.
pub(super) fn drop_files(view: &Retained<WinitView>) {
    for (provider, kind) in files() {
        let view = view.clone();
        // iOS names its file after nothing a person knows.
        let name = unsafe { provider.suggestedName() }.map(|name| name.to_string());
        let name = name.unwrap_or_else(|| match kind {
            "public.image" => "image".to_owned(),
            _ => "file".to_owned(),
        });
        let done = RcBlock::new(move |url: *mut NSURL, _error: *mut NSError| {
            let Some(path) = (unsafe { url.as_ref().and_then(|url| url.path()) }) else {
                return tracing::warn!("iOS gave no file for what was pasted");
            };
            // iOS removes its file when this returns.
            match keep(Path::new(&path.to_string()), &name) {
                Ok(kept) => unsafe {
                    let kept = NSString::from_str(&kept.to_string_lossy());
                    let _: () = msg_send![
                        &view,
                        performSelectorOnMainThread: sel!(winitPasted:),
                        withObject: &*kept,
                        waitUntilDone: false
                    ];
                },
                Err(error) => tracing::warn!("cannot keep what was pasted: {error}"),
            }
        });
        let kind = NSString::from_str(kind);
        unsafe { provider.loadFileRepresentationForTypeIdentifier_completionHandler(&kind, &done) };
    }
}

/// The pasteboard's pictures and files, each with the type to ask for.
fn files() -> Vec<(Retained<NSItemProvider>, &'static str)> {
    let items = unsafe { UIPasteboard::generalPasteboard().itemProviders() };
    let holds = |item: &NSItemProvider, kind: &str| unsafe {
        item.hasItemConformingToTypeIdentifier(&NSString::from_str(kind))
    };
    if items.iter().any(|item| holds(item, "public.text")) {
        return Vec::new();
    }
    items
        .iter_retained()
        .filter_map(|item| {
            // A link is data too, and a picture from a web page comes with one.
            let link = holds(&item, "public.url") && !holds(&item, "public.file-url");
            let kind = match holds(&item, "public.image") {
                true => "public.image",
                false if !link && holds(&item, "public.data") => "public.data",
                false => return None,
            };
            Some((item, kind))
        })
        .collect()
}

/// Copies a file into a new folder of the app's temporary one, as `name` with its own extension.
fn keep(file: &Path, name: &str) -> io::Result<PathBuf> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let next = NEXT.fetch_add(1, Ordering::Relaxed);
    let pasted = env::temp_dir().join("winit-pasted");
    // What an earlier run of the app left there.
    static EMPTIED: Once = Once::new();
    EMPTIED.call_once(|| drop(fs::remove_dir_all(&pasted)));
    let folder = pasted.join(next.to_string());
    fs::create_dir_all(&folder)?;
    let mut name = name.replace('/', "-");
    if let Some(extension) = file.extension().and_then(OsStr::to_str) {
        if Path::new(&name).extension() != Some(OsStr::new(extension)) {
            name = format!("{name}.{extension}");
        }
    }
    let kept = folder.join(name);
    fs::copy(file, &kept)?;
    Ok(kept)
}
