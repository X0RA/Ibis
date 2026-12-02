//! macOS removable/external USB volume discovery, scanning, thumbnails, and file copy.
use super::check_cancelled;
use crate::devices::{
    Device, Item, Message, Visibility,
    cache::{
        IoResult, PartialFile, format_date_from_unix, is_photo_ext, is_video_ext, key,
        preserve_modified,
    },
    transfer::CopyError,
};
use crate::media::decoder::{Cancellation, DecodeRequest, decode};
use image::{DynamicImage, ImageFormat};
use objc2_foundation::{
    NSArray, NSFileManager, NSNumber, NSString, NSURL, NSURLVolumeIsBrowsableKey,
    NSURLVolumeIsEjectableKey, NSURLVolumeIsInternalKey, NSURLVolumeIsLocalKey,
    NSURLVolumeIsRemovableKey, NSURLVolumeLocalizedNameKey, NSVolumeEnumerationOptions,
};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, UNIX_EPOCH},
};
use url::Url;

const COPY_CHUNK: usize = 256 * 1024;

fn url_bool_resource(url: &NSURL, key: &objc2_foundation::NSURLResourceKey) -> Option<bool> {
    let mut value = None;
    let ok = unsafe { url.getResourceValue_forKey_error(&mut value, key) }.is_ok();
    if !ok {
        return None;
    }
    value
        .and_then(|obj| obj.downcast::<NSNumber>().ok())
        .map(|num| num.boolValue())
}

fn url_string_resource(url: &NSURL, key: &objc2_foundation::NSURLResourceKey) -> Option<String> {
    let mut value = None;
    let ok = unsafe { url.getResourceValue_forKey_error(&mut value, key) }.is_ok();
    if !ok {
        return None;
    }
    value
        .and_then(|obj| obj.downcast::<NSString>().ok())
        .map(|s| s.to_string())
}

pub fn discover() -> Vec<Device> {
    let fm = NSFileManager::defaultManager();
    let keys = unsafe {
        NSArray::from_slice(&[
            NSURLVolumeIsLocalKey,
            NSURLVolumeIsInternalKey,
            NSURLVolumeIsRemovableKey,
            NSURLVolumeIsEjectableKey,
            NSURLVolumeIsBrowsableKey,
            NSURLVolumeLocalizedNameKey,
        ])
    };
    let Some(urls) = fm.mountedVolumeURLsIncludingResourceValuesForKeys_options(
        Some(&keys),
        NSVolumeEnumerationOptions::SkipHiddenVolumes,
    ) else {
        return Vec::new();
    };

    let mut devices = Vec::new();
    for url in urls.iter() {
        let Some(path_str) = url.path().map(|s| s.to_string()) else {
            continue;
        };
        if path_str == "/" || path_str.is_empty() {
            continue;
        }
        let is_local = unsafe { url_bool_resource(&url, NSURLVolumeIsLocalKey) }.unwrap_or(false);
        if !is_local {
            continue;
        }
        let is_browsable =
            unsafe { url_bool_resource(&url, NSURLVolumeIsBrowsableKey) }.unwrap_or(true);
        if !is_browsable {
            continue;
        }
        let is_internal =
            unsafe { url_bool_resource(&url, NSURLVolumeIsInternalKey) }.unwrap_or(true);
        let is_removable =
            unsafe { url_bool_resource(&url, NSURLVolumeIsRemovableKey) }.unwrap_or(false);
        let is_ejectable =
            unsafe { url_bool_resource(&url, NSURLVolumeIsEjectableKey) }.unwrap_or(false);
        if is_internal && !is_removable && !is_ejectable {
            continue;
        }
        let path = PathBuf::from(&path_str);
        if !path.is_dir() {
            continue;
        }
        let name = unsafe { url_string_resource(&url, NSURLVolumeLocalizedNameKey) }
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "USB storage".into())
            });
        devices.push(Device {
            locator: serde_json::json!({
                "backend": "volume",
                "path": path_str,
                "phone": false,
            })
            .to_string(),
            name,
            kind: "USB storage".into(),
            phone: false,
        });
    }
    devices
}

pub fn file_uri(path: &Path) -> Option<String> {
    Url::from_file_path(path).ok().map(String::from)
}

pub fn uri_to_path(uri: &str) -> IoResult<PathBuf> {
    let url = Url::parse(uri).map_err(|e| format!("Invalid file URI: {e}"))?;
    if url.scheme() != "file" {
        return Err("Expected a file:// URI".into());
    }
    url.to_file_path()
        .map_err(|_| "Could not resolve file URI to a local path".into())
}

pub fn list_media(root: &Path, cancel: &AtomicBool, emit: &impl Fn(Message)) -> IoResult<usize> {
    if !root.is_dir() {
        return Err("Storage volume is no longer mounted. Reconnect it and try again.".into());
    }
    let mut pending = vec![root.to_path_buf()];
    let mut batch = Vec::new();
    let mut count = 0usize;
    let mut folders = 0usize;
    let mut errors = Vec::new();
    let mut last_update = Instant::now();

    while let Some(folder) = pending.pop() {
        check_cancelled(cancel)?;
        let folder_name = folder
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Volume".into());
        emit(Message::ScanProgress {
            count,
            folders,
            folder: folder_name.clone(),
        });

        match fs::read_dir(&folder) {
            Ok(entries) => {
                for entry in entries {
                    check_cancelled(cancel)?;
                    let entry = match entry {
                        Ok(e) => e,
                        Err(e) => {
                            errors.push(e.to_string());
                            continue;
                        }
                    };
                    let name_os = entry.file_name();
                    let name = name_os.to_string_lossy().into_owned();
                    if name.starts_with('.') {
                        continue;
                    }
                    let path = entry.path();
                    let Ok(meta) = fs::symlink_metadata(&path) else {
                        continue;
                    };
                    let ft = meta.file_type();
                    if ft.is_symlink() {
                        continue;
                    }
                    if ft.is_dir() {
                        pending.push(path);
                        continue;
                    }
                    if !ft.is_file() {
                        continue;
                    }
                    let ext = path
                        .extension()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_ascii_lowercase();
                    let video = is_video_ext(&ext);
                    if !video && !is_photo_ext(&ext) {
                        continue;
                    }
                    let Some(uri) = file_uri(&path) else {
                        continue;
                    };
                    let modified = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let date = format_date_from_unix(modified);
                    batch.push(Item {
                        metadata: Default::default(),
                        visibility: Visibility::Normal,
                        uri,
                        name,
                        video,
                        size: meta.len(),
                        modified,
                        date,
                    });
                    count += 1;
                    if last_update.elapsed() >= Duration::from_millis(250) {
                        emit(Message::ScanProgress {
                            count,
                            folders,
                            folder: folder_name.clone(),
                        });
                        last_update = Instant::now();
                    }
                    if batch.len() >= 100 {
                        emit(Message::Items(std::mem::take(&mut batch)));
                    }
                }
            }
            Err(error) => {
                errors.push(error.to_string());
            }
        }
        folders += 1;
        emit(Message::ScanProgress {
            count,
            folders,
            folder: folder_name,
        });
    }

    if !batch.is_empty() {
        emit(Message::Items(batch));
    }
    if let Some(error) = errors.first() {
        if count == 0 {
            return Err(format!("Could not read volume photos: {error}").into());
        }
        emit(Message::Warning(format!(
            "{} folder(s) could not be read: {error}",
            errors.len()
        )));
    }
    emit(Message::Done);
    Ok(count)
}

fn format_from_extension(path: &Path) -> String {
    let ext = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" => "JPEG".into(),
        "tif" | "tiff" => "TIFF".into(),
        other => other.to_ascii_uppercase(),
    }
}

fn video_thumbnail(source: &Path, partial: &Path, cancel: &AtomicBool) -> bool {
    for seek in ["00:00:00.5", "0"] {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let status = crate::runtime::tool("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-ss",
                seek,
                "-i",
            ])
            .arg(source)
            .args([
                "-frames:v",
                "1",
                "-vf",
                "scale=256:192:force_original_aspect_ratio=decrease",
                "-f",
                "image2",
                "-c:v",
                "png",
            ])
            .arg(partial)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if status.is_ok_and(|s| s.success()) && partial.is_file() {
            return true;
        }
    }
    false
}

pub fn thumbnail(item: &Item, cache_dir: &Path, cancel: &AtomicBool) -> IoResult<Option<PathBuf>> {
    check_cancelled(cancel)?;
    let target = cache_dir.join(format!("{}.png", key(item)));
    if target.is_file() {
        return Ok(Some(target));
    }
    let source = uri_to_path(&item.uri)?;
    let partial = PartialFile::new(&target);
    if item.video {
        if !video_thumbnail(&source, &partial.0, cancel) {
            return Ok(None);
        }
        check_cancelled(cancel)?;
        fs::rename(&partial.0, &target)?;
        return Ok(Some(target));
    }

    let format = format_from_extension(&source);
    let cancel_token = Cancellation {
        generation: Arc::new(AtomicU64::new(0)),
        id: 0,
    };
    let decoded = decode(
        &DecodeRequest {
            path: &source,
            format: &format,
            orientation: 0,
            full: false,
            edge: 256,
        },
        &cancel_token,
    );
    check_cancelled(cancel)?;
    let Ok(decoded) = decoded else {
        return Ok(None);
    };
    let img = DynamicImage::ImageRgba8(decoded.pixels);
    let resized = if img.width() > 256 || img.height() > 192 {
        img.thumbnail(256, 192)
    } else {
        img
    };
    check_cancelled(cancel)?;
    resized.save_with_format(&partial.0, ImageFormat::Png)?;
    fs::rename(&partial.0, &target)?;
    Ok(Some(target))
}

pub fn copy_file_cancellable(
    source: &Path,
    dest: &Path,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<(), CopyError> {
    let mut input = File::open(source).map_err(|e| CopyError::Failed(e.to_string()))?;
    let total = input.metadata().map(|m| m.len()).unwrap_or(0);
    let mut output = File::create(dest).map_err(|e| CopyError::Failed(e.to_string()))?;
    let mut buf = vec![0u8; COPY_CHUNK];
    let mut copied = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(CopyError::Cancelled);
        }
        let n = input
            .read(&mut buf)
            .map_err(|e| CopyError::Failed(e.to_string()))?;
        if n == 0 {
            break;
        }
        output
            .write_all(&buf[..n])
            .map_err(|e| CopyError::Failed(e.to_string()))?;
        copied += n as u64;
        on_progress(copied, total);
    }
    output
        .flush()
        .map_err(|e| CopyError::Failed(e.to_string()))?;
    Ok(())
}

pub fn prepare_original(
    item: &Item,
    cache_dir: &Path,
    cancel: &AtomicBool,
    emit: &impl Fn(Message),
) -> IoResult<PathBuf> {
    check_cancelled(cancel)?;
    let directory = cache_dir.join(key(item));
    fs::create_dir_all(&directory)?;
    let name = Path::new(&item.name)
        .file_name()
        .ok_or("Invalid filename")?;
    let target = directory.join(name);
    if fs::metadata(&target).is_ok_and(|meta| meta.is_file() && meta.len() == item.size) {
        emit(Message::Progress {
            current: item.size,
            total: item.size,
        });
        return Ok(target);
    }
    let source = uri_to_path(&item.uri)?;
    let partial = PartialFile::new(&target);
    let mut last_update = Instant::now();
    emit(Message::Progress {
        current: 0,
        total: item.size,
    });
    copy_file_cancellable(&source, &partial.0, cancel, &mut |current, total| {
        if last_update.elapsed() >= Duration::from_millis(100) || (total > 0 && current >= total) {
            last_update = Instant::now();
            emit(Message::Progress { current, total });
        }
    })
    .map_err(|e| match e {
        CopyError::Cancelled => "Canceled".to_string(),
        CopyError::Failed(msg) => msg,
    })?;
    check_cancelled(cancel)?;
    preserve_modified(&partial.0, item.modified);
    fs::rename(&partial.0, &target)?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, os::unix::fs::symlink};

    fn local_item(path: &Path, modified: u64) -> Item {
        Item {
            metadata: Default::default(),
            visibility: Visibility::Normal,
            uri: file_uri(path).unwrap(),
            name: path.file_name().unwrap().to_string_lossy().into_owned(),
            video: path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mov")),
            size: fs::metadata(path).unwrap().len(),
            modified,
            date: format_date_from_unix(modified),
        }
    }

    #[test]
    fn volume_listing_is_recursive_skips_dotfiles_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("DCIM/100FUJI")).unwrap();
        fs::write(dir.path().join("DCIM/100FUJI/DSCF0001.RAF"), b"raw").unwrap();
        fs::write(dir.path().join("DCIM/100FUJI/DSCF0001.JPG"), b"jpg").unwrap();
        fs::write(
            dir.path().join("DCIM/100FUJI/._DSCF0001.JPG"),
            b"appledouble",
        )
        .unwrap();
        fs::write(dir.path().join("DCIM/CLIP.MOV"), b"vid").unwrap();
        fs::write(dir.path().join("README.txt"), b"ignore").unwrap();
        symlink(dir.path(), dir.path().join("loop")).unwrap();

        let messages = RefCell::new(Vec::new());
        let cancel = AtomicBool::new(false);
        let count = list_media(dir.path(), &cancel, &|m| messages.borrow_mut().push(m)).unwrap();
        assert_eq!(count, 3);
        let messages = messages.into_inner();
        let items: Vec<_> = messages
            .iter()
            .filter_map(|m| match m {
                Message::Items(items) => Some(items),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(items.len(), 3);
        assert!(items.iter().any(|i| i.name == "DSCF0001.RAF" && !i.video));
        assert!(items.iter().any(|i| i.name == "DSCF0001.JPG" && !i.video));
        assert!(items.iter().any(|i| i.name == "CLIP.MOV" && i.video));
        assert!(matches!(messages.last(), Some(Message::Done)));
    }

    #[test]
    fn original_copy_sanitizes_name_caches_and_cleans_on_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("sample.MOV");
        let data = vec![7u8; 600 * 1024];
        fs::write(&src, &data).unwrap();

        let mut item = local_item(&src, 1_700_000_000);
        item.name = "../../sample.MOV".into();
        let cache = tempfile::tempdir().unwrap();
        let cancel = AtomicBool::new(false);

        let target = prepare_original(&item, cache.path(), &cancel, &|_| {}).unwrap();
        assert!(target.starts_with(cache.path()));
        assert_eq!(target.file_name().unwrap(), "sample.MOV");
        assert_eq!(fs::read(&target).unwrap(), data);

        // Cache hit after source removal
        fs::remove_file(&src).unwrap();
        assert_eq!(
            prepare_original(&item, cache.path(), &cancel, &|_| {}).unwrap(),
            target
        );

        // Cancellation cleans up partial file
        let src2 = dir.path().join("cancel.MOV");
        fs::write(&src2, vec![1u8; 1024 * 1024]).unwrap();
        let item2 = local_item(&src2, 2);
        let cancel2 = AtomicBool::new(false);
        let res = prepare_original(&item2, cache.path(), &cancel2, &|msg| {
            if matches!(msg, Message::Progress { current, .. } if current > 0) {
                cancel2.store(true, Ordering::Relaxed);
            }
        });
        assert!(res.is_err());
        assert_eq!(
            fs::read_dir(cache.path().join(key(&item2)))
                .unwrap()
                .count(),
            0
        );
    }
}
