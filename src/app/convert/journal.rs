//! Lightweight crash-recovery journal for in-flight conversion replacements.
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JournalEntry {
    pub id: u64,
    #[serde(default)]
    pub pid: u32,
    pub src: PathBuf,
    pub tmp: PathBuf,
    pub target: PathBuf,
    pub stage: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct JournalFile {
    entries: Vec<JournalEntry>,
}

pub struct ConvertJournal {
    path: PathBuf,
    lock: Mutex<JournalFile>,
}

impl ConvertJournal {
    pub fn open(path: PathBuf) -> Self {
        let loaded = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            path,
            lock: Mutex::new(loaded),
        }
    }

    pub fn begin(&self, entry: JournalEntry) {
        let mut guard = self.lock.lock().unwrap();
        guard.entries.retain(|e| e.id != entry.id);
        guard.entries.push(entry);
        self.flush_locked(&guard);
    }

    pub fn set_stage(&self, id: u64, stage: &str) {
        let mut guard = self.lock.lock().unwrap();
        if let Some(entry) = guard.entries.iter_mut().find(|e| e.id == id) {
            entry.stage = stage.to_string();
        }
        self.flush_locked(&guard);
    }

    pub fn finish(&self, id: u64) {
        let mut guard = self.lock.lock().unwrap();
        guard.entries.retain(|e| e.id != id);
        self.flush_locked(&guard);
    }

    fn flush_locked(&self, file: &JournalFile) {
        if file.entries.is_empty() {
            let _ = fs::remove_file(&self.path);
            return;
        }
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = self
            .path
            .with_extension(format!("json.{}.tmp", std::process::id()));
        if let Ok(bytes) = serde_json::to_vec(file)
            && fs::write(&tmp, bytes).is_ok()
        {
            let _ = fs::rename(tmp, &self.path);
        }
    }
}

/// Returns the per-process journal path inside a dedicated `journals/` subdirectory
/// so startup reconciliation never scans thousands of edit records in `data_dir`.
pub fn process_journal_path(data_dir: &Path) -> PathBuf {
    data_dir
        .join("journals")
        .join(format!("convert-journal-{}.json", std::process::id()))
}

/// Called once at startup to recover any interrupted conversion from a previous crash:
/// - Reconciles legacy `convert-journal.json` and per-PID `journals/convert-journal-*.json`.
/// - Completes interrupted `tmp -> target` swaps or rolls back interrupted undo moves.
/// - Cleans orphaned temp files and ExifTool `_exiftool_tmp` leftovers.
pub fn reconcile_on_startup() {
    reconcile_dir(&crate::paths::data_dir());
}

pub fn reconcile_dir(data_dir: &Path) {
    let legacy = data_dir.join("convert-journal.json");
    if legacy.is_file() {
        reconcile_in(&legacy);
    }
    let journals_dir = data_dir.join("journals");
    if let Ok(entries) = fs::read_dir(&journals_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if s.starts_with("convert-journal-") && s.ends_with(".json") {
                reconcile_in(&entry.path());
            }
        }
    }
    // Keep checking root-level per-PID journals left by older app versions until every
    // legacy journal (including any owned by a still-running older process) is reconciled.
    let marker = journals_dir.join(".legacy-migrated");
    if !marker.is_file() {
        let mut any_remaining = false;
        if let Ok(entries) = fs::read_dir(data_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let s = name.to_string_lossy();
                if s.starts_with("convert-journal-") && s.ends_with(".json") {
                    let path = entry.path();
                    reconcile_in(&path);
                    if path.is_file() {
                        any_remaining = true;
                    }
                }
            }
        }
        if !any_remaining && fs::create_dir_all(&journals_dir).is_ok() {
            let _ = fs::write(&marker, b"1");
        }
    }
}

fn is_other_live_process(pid: u32) -> bool {
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    #[cfg(unix)]
    {
        // kill(pid, 0) returns 0 or EPERM if the process exists.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        unsafe extern "system" {
            fn OpenProcess(
                desired_access: u32,
                inherit_handles: i32,
                process_id: u32,
            ) -> *mut std::ffi::c_void;
            fn GetExitCodeProcess(process: *mut std::ffi::c_void, exit_code: *mut u32) -> i32;
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        }
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;
        const ERROR_ACCESS_DENIED: i32 = 5;
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return std::io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED);
        }
        let mut code: u32 = 0;
        let ok = unsafe { GetExitCodeProcess(handle, &mut code) } != 0;
        unsafe { CloseHandle(handle) };
        ok && code == STILL_ACTIVE
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

fn remove_exiftool_leftover(tmp: &Path) {
    let mut os = tmp.as_os_str().to_os_string();
    os.push("_exiftool_tmp");
    let _ = fs::remove_file(PathBuf::from(os));
}

pub fn reconcile_in(journal_path: &Path) {
    let Ok(bytes) = fs::read(journal_path) else {
        return;
    };
    let Ok(file) = serde_json::from_slice::<JournalFile>(&bytes) else {
        let _ = fs::remove_file(journal_path);
        return;
    };
    let mut kept = Vec::new();
    for entry in file.entries {
        if is_other_live_process(entry.pid) {
            kept.push(entry);
            continue;
        }
        if entry.stage == "undo_aside" {
            if entry.tmp.is_file() {
                if !crate::fileops::path_exists(&entry.src)
                    && !crate::fileops::path_exists(&entry.target)
                {
                    let _ = fs::rename(&entry.tmp, &entry.target);
                } else if crate::fileops::path_exists(&entry.src) {
                    let _ = fs::remove_file(&entry.tmp);
                }
            }
            continue;
        }
        let swap_ready = (entry.stage == "trashed_src" || entry.stage == "trashing_src")
            && entry.tmp.is_file()
            && !crate::fileops::path_exists(&entry.src)
            && !crate::fileops::path_exists(&entry.target);
        if swap_ready {
            let _ = fs::rename(&entry.tmp, &entry.target);
        } else if entry.tmp.is_file() {
            let _ = fs::remove_file(&entry.tmp);
        }
        remove_exiftool_leftover(&entry.tmp);
    }
    if kept.is_empty() {
        let _ = fs::remove_file(journal_path);
    } else if let Ok(bytes) = serde_json::to_vec_pretty(&JournalFile { entries: kept }) {
        let _ = fs::write(journal_path, bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_reconcile_completes_interrupted_swap_and_cleans_orphan_temps() {
        let dir = tempfile::tempdir().unwrap();
        let journal_path = dir.path().join("convert-journal.json");
        let tmp_swap = dir.path().join("photo.ibis-convert-tmp.1.jpg");
        let target_swap = dir.path().join("photo.jpg");
        fs::write(&tmp_swap, b"new-content").unwrap();

        let tmp_orphan = dir.path().join("other.ibis-convert-tmp.2.webp");
        fs::write(&tmp_orphan, b"partial").unwrap();

        let journal = ConvertJournal::open(journal_path.clone());
        journal.begin(JournalEntry {
            id: 1,
            pid: 0,
            src: target_swap.clone(),
            tmp: tmp_swap.clone(),
            target: target_swap.clone(),
            stage: "trashing_src".into(),
        });
        journal.begin(JournalEntry {
            id: 2,
            pid: 0,
            src: dir.path().join("other.png"),
            tmp: tmp_orphan.clone(),
            target: dir.path().join("other.webp"),
            stage: "encoding".into(),
        });

        reconcile_in(&journal_path);
        assert_eq!(fs::read(&target_swap).unwrap(), b"new-content");
        assert!(!tmp_swap.exists());
        assert!(!tmp_orphan.exists());
        assert!(!journal_path.exists());
    }
}
