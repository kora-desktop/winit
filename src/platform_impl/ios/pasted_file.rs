//! Keeping a pasted file past the moment iOS removes its own. Plain files only, so its tests run
//! on any host.
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::{fs, io};

/// Keeps `file` in `folder` as `name` with its own extension. It is linked rather than copied
/// where it can be, as it can from iOS's temporary folder, so a file of any size is kept at once
/// and the app can refuse one too large before reading any of it.
pub(crate) fn keep(file: &Path, folder: &Path, name: &str) -> io::Result<PathBuf> {
    fs::create_dir_all(folder)?;
    let mut name = name.replace('/', "-");
    if let Some(extension) = file.extension().and_then(OsStr::to_str) {
        if Path::new(&name).extension() != Some(OsStr::new(extension)) {
            name = format!("{name}.{extension}");
        }
    }
    let kept = folder.join(name);
    if fs::hard_link(file, &kept).is_err() {
        fs::copy(file, &kept)?;
    }
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use super::keep;
    use std::fs;
    use std::path::PathBuf;

    fn scratch(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("winit-pasted-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_pasted_file_is_linked_not_copied_and_outlives_ios_s_own() {
        let dir = scratch("link");
        let given = dir.join("A1B2.png");
        let large = vec![7u8; 17 * 1024 * 1024];
        fs::write(&given, &large).unwrap();

        let kept = keep(&given, &dir.join("0"), "Holiday").unwrap();
        assert_eq!(kept, dir.join("0").join("Holiday.png"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let (given, kept) = (fs::metadata(&given).unwrap(), fs::metadata(&kept).unwrap());
            assert_eq!(given.ino(), kept.ino(), "the same file, nothing copied");
        }
        // iOS removes its file once the paste is handed over.
        fs::remove_file(&given).unwrap();
        assert_eq!(fs::metadata(&kept).unwrap().len(), large.len() as u64);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_name_keeps_its_extension_once_and_no_slash() {
        let dir = scratch("names");
        let given = dir.join("x.pdf");
        fs::write(&given, b"%PDF").unwrap();

        let kept = keep(&given, &dir.join("1"), "Trip/plan.pdf").unwrap();
        assert_eq!(kept.file_name().unwrap(), "Trip-plan.pdf");
        assert_eq!(fs::read(&kept).unwrap(), b"%PDF");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_that_cannot_be_linked_is_copied() {
        let dir = scratch("copy");
        let given = dir.join("x.png");
        fs::write(&given, b"picture").unwrap();
        // A link cannot replace a file, as it cannot cross to another disk: both copy instead.
        let folder = dir.join("2");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("Holiday.png"), b"older").unwrap();

        let kept = keep(&given, &folder, "Holiday").unwrap();
        assert_eq!(fs::read(&kept).unwrap(), b"picture");
        fs::remove_file(&given).unwrap();
        assert_eq!(fs::read(&kept).unwrap(), b"picture");
        fs::remove_dir_all(&dir).unwrap();
    }
}
