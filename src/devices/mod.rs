#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod cache;
pub mod dates;
pub mod filter;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod iphone_db;
pub mod item;
pub mod source_apps;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod transfer;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod unsupported;

use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

pub use dates::SubfolderMode;
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    allow(unused_imports)
)]
pub use item::{Capture, Item, Metadata, Origin, Visibility};

#[cfg(target_os = "linux")]
pub use linux::{Job, discover, start};
#[cfg(target_os = "macos")]
pub use macos::{Job, discover, start};
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub use unsupported::{Job, discover, start};

pub fn is_supported() -> bool {
    cfg!(any(target_os = "linux", target_os = "macos"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub locator: String,
    pub name: String,
    pub kind: String,
    pub phone: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub struct DeviceLocator {
    #[serde(default)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub usb: String,
    #[serde(default)]
    pub serial: String,
    #[serde(default)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub sysfs: String,
    #[serde(default)]
    pub phone: bool,
    #[serde(default)]
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub backend: String,
    #[serde(default)]
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub path: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictAction {
    Rename,
    Skip,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConflictReply {
    pub action: ConflictAction,
    pub apply_to_all: bool,
}

#[derive(Clone, Debug)]
pub struct ConflictPrompt {
    pub file_name: String,
    pub target_path: String,
    pub renamed_name: String,
    pub existing_size: u64,
    pub incoming_size: u64,
    pub remaining_count: usize,
}

/// Coordinates per-file filename conflict prompts between the import worker thread and the UI.
pub type ConflictGate = crate::fileops::ConflictGate<ConflictReply>;

#[derive(Clone, Debug, Default)]
pub struct ImportSummary {
    pub destination: PathBuf,
    pub copied: usize,
    pub renamed: usize,
    pub skipped: usize,
    pub failed: usize,
    pub cancelled: bool,
    pub first_error: Option<String>,
}

#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub enum Request {
    List(DeviceLocator),
    Thumbnails(Vec<Item>),
    Open(Item),
    Import {
        items: Vec<Item>,
        destination: PathBuf,
        subfolders: SubfolderMode,
        conflict_gate: Arc<ConflictGate>,
    },
}

#[derive(Debug)]
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub enum Message {
    Status(String),
    Items(Vec<Item>),
    ScanProgress {
        count: usize,
        folders: usize,
        folder: String,
    },
    Done,
    Warning(String),
    Error(String),
    Thumbnail {
        uri: String,
        path: Option<PathBuf>,
    },
    Progress {
        current: u64,
        total: u64,
    },
    Original(PathBuf),
    ImportProgress {
        index: usize,
        total_files: usize,
        file_name: String,
        file_current: u64,
        file_total: u64,
    },
    ImportConflict(ConflictPrompt),
    ImportFinished(ImportSummary),
    Exit,
}

/// Computes the next available unique filename in `dir`, e.g. `IMG_0001 (1).JPG`.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub fn unique_target_path(dir: &Path, file_name: &str) -> PathBuf {
    crate::fileops::unique_target_path(dir, file_name, crate::fileops::SuffixStyle::Paren)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_target_path_increments_suffix_preserving_extension() {
        let dir = tempfile::tempdir().unwrap();
        let first = unique_target_path(dir.path(), "IMG_0001.JPG");
        assert_eq!(first, dir.path().join("IMG_0001.JPG"));
        std::fs::write(&first, b"a").unwrap();

        let second = unique_target_path(dir.path(), "IMG_0001.JPG");
        assert_eq!(second, dir.path().join("IMG_0001 (1).JPG"));
        std::fs::write(&second, b"b").unwrap();

        let third = unique_target_path(dir.path(), "IMG_0001.JPG");
        assert_eq!(third, dir.path().join("IMG_0001 (2).JPG"));

        let no_ext = dir.path().join("README");
        std::fs::write(&no_ext, b"x").unwrap();
        assert_eq!(
            unique_target_path(dir.path(), "README"),
            dir.path().join("README (1)")
        );
    }

    #[test]
    fn conflict_gate_wakes_on_response_and_cancellation() {
        let gate = ConflictGate::new();
        let worker_gate = gate.clone();
        let handle = std::thread::spawn(move || worker_gate.wait(|| false));
        gate.respond(ConflictReply {
            action: ConflictAction::Rename,
            apply_to_all: true,
        });
        assert_eq!(
            handle.join().unwrap(),
            Some(ConflictReply {
                action: ConflictAction::Rename,
                apply_to_all: true,
            })
        );

        let gate2 = ConflictGate::new();
        let worker_gate2 = gate2.clone();
        let handle2 = std::thread::spawn(move || worker_gate2.wait(|| false));
        gate2.cancel();
        assert_eq!(handle2.join().unwrap(), None);
    }
}
