//! Shared device preview cache, media extension tables, and timestamp helpers (Linux & macOS).
use crate::devices::Item;
use chrono::{DateTime, Local};
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, UNIX_EPOCH},
};

pub type IoResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

const PHOTOS: &[&str] = &[
    "jpg", "jpeg", "png", "heic", "heif", "avif", "webp", "tif", "tiff", "gif", "bmp", "raf",
    "raw", "dng", "cr2", "cr3", "nef", "arw", "orf", "rw2", "jxl",
];

const VIDEOS: &[&str] = &[
    "mov", "mp4", "m4v", "avi", "mts", "m2ts", "mpg", "mpeg", "mkv", "webm", "3gp",
];

pub fn is_photo_ext(ext: &str) -> bool {
    PHOTOS.contains(&ext)
}

pub fn is_video_ext(ext: &str) -> bool {
    VIDEOS.contains(&ext)
}

pub fn format_date_from_unix(modified_secs: u64) -> String {
    i64::try_from(modified_secs)
        .ok()
        .filter(|&value| value > 0)
        .and_then(|value| DateTime::from_timestamp(value, 0))
        .map(|value| value.with_timezone(&Local).format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

pub fn preserve_modified(path: &Path, modified_secs: u64) {
    if modified_secs == 0 {
        return;
    }
    if let Ok(file) = fs::File::options().write(true).open(path) {
        let _ = file.set_modified(UNIX_EPOCH + Duration::from_secs(modified_secs));
    }
}

pub fn directory() -> IoResult<PathBuf> {
    let uid = unsafe { libc::getuid() };
    let path = std::env::temp_dir().join(format!("ibis-device-{uid}"));
    match fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    let metadata = fs::symlink_metadata(&path)?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err("The device preview cache directory is not private.".into());
    }
    Ok(path)
}

pub fn key(item: &Item) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("{}|{}|{}", item.uri, item.modified, item.size));
    format!("{:x}", hasher.finalize())
}

pub struct PartialFile(pub PathBuf);

impl PartialFile {
    pub fn new(target: &Path) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let suffix = NEXT.fetch_add(1, Ordering::Relaxed);
        let parent = target.parent().unwrap_or_else(|| Path::new("."));
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        Self(parent.join(format!(".{name}.{}.{}.part", std::process::id(), suffix)))
    }
}

impl Drop for PartialFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::Visibility;

    #[test]
    fn cache_keys_change_when_source_changes() {
        let item = Item {
            metadata: Default::default(),
            visibility: Visibility::Normal,
            uri: "gphoto2://test/a.jpg".into(),
            name: "a.jpg".into(),
            video: false,
            size: 100,
            modified: 1,
            date: String::new(),
        };
        assert_ne!(
            key(&item),
            key(&Item {
                size: 101,
                ..item.clone()
            })
        );
        assert_ne!(
            key(&item),
            key(&Item {
                modified: 2,
                ..item.clone()
            })
        );
    }

    #[test]
    fn private_cache_directory_is_created_with_user_only_mode() {
        let dir = directory().unwrap();
        let meta = fs::symlink_metadata(&dir).unwrap();
        assert!(meta.is_dir());
        assert_eq!(meta.mode() & 0o077, 0);
    }
}
