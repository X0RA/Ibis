use std::path::{Path, PathBuf};

#[cfg(any(target_os = "linux", target_os = "windows"))]
pub type TrashUndo = Vec<trash::TrashItem>;
#[cfg(target_os = "macos")]
pub type TrashUndo = Vec<(PathBuf, PathBuf)>;
#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
pub type TrashUndo = Vec<PathBuf>;

#[cfg(any(target_os = "linux", target_os = "windows"))]
pub fn trash_file(path: &Path) -> Result<TrashUndo, String> {
    let before: std::collections::HashSet<_> = trash::os_limited::list()
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|item| item.id)
        .collect();
    trash::delete(path).map_err(|e| e.to_string())?;
    let after = trash::os_limited::list().map_err(|e| e.to_string())?;
    Ok(after
        .into_iter()
        .filter(|item| item.original_path() == path && !before.contains(&item.id))
        .collect())
}

/// Batch-trash multiple files while listing the OS Trash at most twice total (instead of 2*N).
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub fn trash_files(paths: &[PathBuf]) -> Vec<(PathBuf, Result<TrashUndo, String>)> {
    use std::collections::{HashMap, HashSet};
    if paths.len() <= 1 {
        return paths.iter().map(|p| (p.clone(), trash_file(p))).collect();
    }
    let before: HashSet<_> = match trash::os_limited::list() {
        Ok(list) => list.into_iter().map(|item| item.id).collect(),
        Err(err) => {
            let msg = err.to_string();
            return paths
                .iter()
                .map(|p| (p.clone(), Err(msg.clone())))
                .collect();
        }
    };
    let mut delete_results: Vec<(PathBuf, Result<(), String>)> = Vec::with_capacity(paths.len());
    for path in paths {
        delete_results.push((path.clone(), trash::delete(path).map_err(|e| e.to_string())));
    }
    let after = match trash::os_limited::list() {
        Ok(list) => list,
        Err(err) => {
            let msg = err.to_string();
            return delete_results
                .into_iter()
                .map(|(p, r)| (p, r.and_then(|()| Err(msg.clone()))))
                .collect();
        }
    };
    let mut by_original: HashMap<PathBuf, Vec<trash::TrashItem>> = HashMap::new();
    for item in after {
        if !before.contains(&item.id) {
            by_original
                .entry(item.original_path())
                .or_default()
                .push(item);
        }
    }
    delete_results
        .into_iter()
        .map(|(path, res)| match res {
            Ok(()) => {
                let items = by_original.remove(&path).unwrap_or_default();
                (path, Ok(items))
            }
            Err(err) => (path, Err(err)),
        })
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn trash_files(paths: &[PathBuf]) -> Vec<(PathBuf, Result<TrashUndo, String>)> {
    paths.iter().map(|p| (p.clone(), trash_file(p))).collect()
}
#[cfg(target_os = "macos")]
fn path_to_nsurl(
    path: &Path,
) -> Result<impl std::ops::Deref<Target = objc2_foundation::NSURL> + use<>, String> {
    use std::{
        ffi::{CString, c_char},
        os::unix::ffi::OsStrExt,
        ptr::NonNull,
    };

    let bytes = path.as_os_str().as_bytes();
    let cstr = CString::new(bytes).map_err(|_| "File path contains an interior NUL byte")?;
    let is_dir = path.symlink_metadata().is_ok_and(|m| m.is_dir());
    let ptr = NonNull::new(cstr.as_ptr() as *mut c_char).unwrap();
    Ok(unsafe {
        objc2_foundation::NSURL::fileURLWithFileSystemRepresentation_isDirectory_relativeToURL(
            ptr, is_dir, None,
        )
    })
}

#[cfg(target_os = "macos")]
fn nsurl_to_path(url: &objc2_foundation::NSURL) -> Result<PathBuf, String> {
    use std::{
        ffi::{CStr, OsStr},
        os::unix::ffi::OsStrExt,
    };

    let ptr = url.fileSystemRepresentation();
    let bytes = unsafe { CStr::from_ptr(ptr.as_ptr()) }.to_bytes();
    if bytes.is_empty() {
        return Err("macOS reported an invalid Trash URL".into());
    }
    Ok(PathBuf::from(OsStr::from_bytes(bytes)))
}

#[cfg(target_os = "macos")]
pub fn trash_file(path: &Path) -> Result<TrashUndo, String> {
    use objc2_foundation::NSFileManager;

    let original = std::path::absolute(path).map_err(|e| e.to_string())?;
    let src_url = path_to_nsurl(&original)?;
    let fm = NSFileManager::defaultManager();
    let mut resulting = None;
    fm.trashItemAtURL_resultingItemURL_error(&src_url, Some(&mut resulting))
        .map_err(|err| err.localizedDescription().to_string())?;
    let trashed_url = resulting.ok_or("macOS did not report the trashed item location")?;
    let trashed_path = nsurl_to_path(&trashed_url)?;
    Ok(vec![(original, trashed_path)])
}
#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
pub fn trash_file(path: &Path) -> Result<TrashUndo, String> {
    trash::delete(path).map_err(|e| e.to_string())?;
    Ok(vec![])
}
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub fn undo(items: TrashUndo) -> Result<(), String> {
    trash::os_limited::restore_all(items).map_err(|e| e.to_string())
}
#[cfg(target_os = "macos")]
pub fn undo(items: TrashUndo) -> Result<(), String> {
    use objc2_foundation::NSFileManager;

    if items.is_empty() {
        return Err("Nothing to restore".into());
    }
    let fm = NSFileManager::defaultManager();
    for (original, trashed) in items {
        if original.symlink_metadata().is_ok() {
            return Err(format!(
                "Cannot restore: {} already exists",
                original.display()
            ));
        }
        if trashed.symlink_metadata().is_err() {
            return Err("Trashed file is no longer in Trash".into());
        }
        if let Some(parent) = original.parent()
            && !parent.exists()
        {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let src_url = path_to_nsurl(&trashed)?;
        let dst_url = path_to_nsurl(&original)?;
        fm.moveItemAtURL_toURL_error(&src_url, &dst_url)
            .map_err(|err| err.localizedDescription().to_string())?;
    }
    Ok(())
}
#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
pub fn undo(_: TrashUndo) -> Result<(), String> {
    Err("Use your system Trash to restore files on this platform".into())
}

/// No-clobber move, including across filesystems. Originals survive a failed copy.
pub fn move_file(source: &Path, folder: &Path) -> Result<PathBuf, String> {
    let target = folder.join(source.file_name().ok_or("Missing filename")?);
    if source == target {
        return Err("Source and destination are the same".into());
    }
    match crate::app::organize::rename_exclusive_same_fs(source, &target) {
        Ok(Some(true)) => return Ok(target),
        Ok(Some(false)) => return Err("Destination file already exists".into()),
        Ok(None) => {}
        Err(err) => return Err(err.to_string()),
    }
    let mut input = std::fs::File::open(source).map_err(|e| e.to_string())?;
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .map_err(|e| e.to_string())?;
    if let Err(error) = std::io::copy(&mut input, &mut output) {
        let _ = std::fs::remove_file(&target);
        return Err(error.to_string());
    }
    let metadata = input.metadata().map_err(|e| e.to_string())?;
    output
        .set_permissions(metadata.permissions())
        .map_err(|e| e.to_string())?;
    let mut times = std::fs::FileTimes::new();
    if let Ok(time) = metadata.modified() {
        times = times.set_modified(time);
    }
    if let Ok(time) = metadata.accessed() {
        times = times.set_accessed(time);
    }
    if let Err(error) = output.set_times(times).and_then(|()| output.sync_all()) {
        drop(output);
        let _ = std::fs::remove_file(&target);
        return Err(error.to_string());
    }
    drop(output);
    #[cfg(unix)]
    {
        let dir_sync = std::fs::File::open(folder).and_then(|dir| dir.sync_all());
        if let Err(err) = dir_sync
            && !matches!(
                err.kind(),
                std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported
            )
            && !matches!(
                err.raw_os_error(),
                Some(libc::EINVAL | libc::EBADF | libc::EOPNOTSUPP)
            )
        {
            let _ = std::fs::remove_file(&target);
            return Err(err.to_string());
        }
    }
    std::fs::remove_file(source).map_err(|e| e.to_string())?;
    Ok(target)
}
pub fn reveal(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let uri = url::Url::from_file_path(path).map_err(|_| "Invalid file path")?;
        let result = std::process::Command::new("dbus-send")
            .args([
                "--session",
                "--type=method_call",
                "--print-reply",
                "--reply-timeout=2000",
                "--dest=org.freedesktop.FileManager1",
                "/org/freedesktop/FileManager1",
                "org.freedesktop.FileManager1.ShowItems",
            ])
            .arg(format!("array:string:{uri}"))
            .arg("string:")
            .status();
        if result.is_ok_and(|s| s.success()) {
            return Ok(());
        }
        std::process::Command::new("xdg-open")
            .arg(path.parent().unwrap_or(path))
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "windows")]
    {
        let mut command = std::process::Command::new("explorer");
        crate::runtime::restore_external_environment(&mut command);
        command
            .arg(format!("/select,{}", path.display()))
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn choose_folder() -> Result<Option<PathBuf>, String> {
    Ok(rfd::FileDialog::new()
        .set_title("Choose a photo or video folder")
        .pick_folder())
}

pub fn choose_import_folder(initial: Option<&Path>) -> Result<Option<PathBuf>, String> {
    let mut dialog = rfd::FileDialog::new().set_title("Choose destination folder for import");
    if let Some(dir) = initial
        && dir.is_dir()
    {
        dialog = dialog.set_directory(dir);
    }
    Ok(dialog.pick_folder())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn move_never_overwrites() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let src = d.path().join("a.jpg");
        std::fs::write(&src, b"source").unwrap();
        std::fs::write(out.join("a.jpg"), b"existing").unwrap();
        assert!(move_file(&src, &out).is_err());
        assert_eq!(std::fs::read(&src).unwrap(), b"source");
        assert_eq!(std::fs::read(out.join("a.jpg")).unwrap(), b"existing");
    }
    #[test]
    fn move_preserves_content_and_timestamp() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let source = d.path().join("photo.jpg");
        std::fs::write(&source, b"original bytes").unwrap();
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        std::fs::File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(time))
            .unwrap();
        let target = move_file(&source, &out).unwrap();
        assert!(!source.exists());
        assert_eq!(std::fs::read(&target).unwrap(), b"original bytes");
        assert_eq!(std::fs::metadata(target).unwrap().modified().unwrap(), time);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_trash_and_undo_round_trip_and_no_clobber() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("ibis-trash-test.jpg");
        std::fs::write(&file, b"hello macos trash").unwrap();

        let undo_items = trash_file(&file).unwrap();
        assert!(!file.exists());
        assert_eq!(undo_items.len(), 1);
        assert!(undo_items[0].1.exists());

        undo(undo_items).unwrap();
        assert!(file.exists());
        assert_eq!(std::fs::read(&file).unwrap(), b"hello macos trash");

        // Trash again and create a replacement at original path: undo must refuse to clobber.
        let undo_items = trash_file(&file).unwrap();
        let trashed_path = undo_items[0].1.clone();
        std::fs::write(&file, b"replacement").unwrap();
        assert!(undo(undo_items).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"replacement");
        // Clean up the test artifact from Trash.
        let _ = std::fs::remove_file(trashed_path);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_nsurl_round_trips_non_utf8_bytes() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let raw = PathBuf::from(OsStr::from_bytes(b"/tmp/ibis-nonutf8-\xff-\xfe.jpg"));
        let url = path_to_nsurl(&raw).unwrap();
        let back = nsurl_to_path(&url).unwrap();
        assert_eq!(back.as_os_str().as_bytes(), raw.as_os_str().as_bytes());
    }
}
