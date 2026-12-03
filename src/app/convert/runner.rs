//! Transactional batch conversion runner, conflict resolution, and verified Trash-based undo.
use super::{
    journal::{ConvertJournal, JournalEntry, process_journal_path},
    plan::{ConvertPlan, PlannedConvertItem},
};
use crate::app::{
    file_actions,
    library::records::{self, Edit, migrate_ibis_records_in},
};
use crate::media::{
    ImageEntry,
    decoder::Cancellation,
    encode::{
        CollisionPolicy, OutputConfig, OutputMode, PhotoConfig, VideoConfig, metadata, photo, video,
    },
    scan_filter::CONVERT_TEMP_MARKER,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashSet, VecDeque},
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

/// Concurrency limits for batch execution (photos and videos run in separate phases).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConvertConcurrency {
    pub photo_workers: usize,
    pub video_workers: usize,
}

impl Default for ConvertConcurrency {
    fn default() -> Self {
        Self {
            photo_workers: 1,
            video_workers: 1,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ConvertConflictPrompt {
    pub file_name: String,
    pub target_path: String,
    pub renamed_name: String,
    pub existing_size: u64,
    pub incoming_size: u64,
    pub remaining_count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConvertConflictAction {
    Rename,
    Skip,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConvertConflictReply {
    pub action: ConvertConflictAction,
    pub apply_to_all: bool,
}

pub type ConvertConflictGate = crate::fileops::ConflictGate<ConvertConflictReply>;

#[derive(Clone, Debug)]
pub struct ConvertUndoItem {
    pub source: PathBuf,
    pub target: PathBuf,
    pub target_size: u64,
    pub target_sha256: [u8; 32],
    pub trashed: file_actions::TrashUndo,
    pub original_entry: ImageEntry,
    pub original_edit: Option<Edit>,
    pub folder: PathBuf,
}

#[derive(Clone, Debug)]
pub struct ConvertUndoRecord {
    pub items: Vec<ConvertUndoItem>,
}

#[derive(Clone, Debug, Default)]
pub struct ConvertSummary {
    pub converted: usize,
    pub skipped: usize,
    pub failed: usize,
    pub cancelled: bool,
    pub total_input_bytes: u64,
    pub total_output_bytes: u64,
    pub first_error: Option<String>,
    pub skip_notes: Vec<String>,
    /// Pairs of `(original_path, new_path)` for outputs that live inside the library (to refresh).
    pub replaced_paths: Vec<(PathBuf, PathBuf)>,
    /// Newly created paths in Save-to-Folder mode (may or may not be inside the open folder).
    pub created_paths: Vec<PathBuf>,
    pub destination: PathBuf,
    pub output_mode: OutputMode,
    pub undo: Option<ConvertUndoRecord>,
}

#[derive(Clone, Debug)]
pub enum ConvertEvent {
    Progress {
        completed: usize,
        total: usize,
        current_name: String,
        file_fraction: f32,
        detail: String,
        bytes_saved: i64,
    },
    Conflict(ConvertConflictPrompt),
    Done(ConvertSummary),
}

fn file_sha256(path: &Path) -> std::io::Result<[u8; 32]> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

static TEMP_NONCE: AtomicU64 = AtomicU64::new(1);

fn make_temp_sibling(target: &Path, seq: u64) -> PathBuf {
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    let stem = target
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "file".into());
    let ext = target
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tmp".into());
    let pid = std::process::id();
    let nonce = TEMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    dir.join(format!(
        "{stem}{CONVERT_TEMP_MARKER}{pid}.{seq}.{nonce}.{nanos}.{ext}"
    ))
}

/// Writes `bytes` to a brand-new temporary file (`create_new(true)`, mode `0600` on Unix)
/// so a pre-existing file or symlink at `path` can never be truncated or followed.
fn write_temp_file_exclusive(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    file.flush()
}

/// Copies the source file's permissions onto the temporary output so private files
/// (e.g. mode `0600`) never become world-readable after conversion.
fn copy_file_permissions(src: &Path, dst: &Path) {
    if let Ok(meta) = fs::metadata(src) {
        let _ = fs::set_permissions(dst, meta.permissions());
    }
}

fn rename_with_retry(src: &Path, dst: &Path) -> std::io::Result<()> {
    let mut last_err = None;
    for attempt in 0..5 {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt < 4 {
                    std::thread::sleep(std::time::Duration::from_millis(60 * (attempt + 1)));
                }
            }
        }
    }
    Err(last_err.unwrap())
}

#[cfg(target_os = "macos")]
fn atomic_rename_no_clobber(src: &Path, dst: &Path) -> Option<std::io::Result<()>> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let s = CString::new(src.as_os_str().as_bytes()).ok()?;
    let d = CString::new(dst.as_os_str().as_bytes()).ok()?;
    let rc = unsafe { libc::renamex_np(s.as_ptr(), d.as_ptr(), libc::RENAME_EXCL) };
    if rc == 0 {
        Some(Ok(()))
    } else {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EEXIST) {
            Some(Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "Destination already exists",
            )))
        } else {
            None
        }
    }
}

#[cfg(target_os = "linux")]
fn atomic_rename_no_clobber(src: &Path, dst: &Path) -> Option<std::io::Result<()>> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let s = CString::new(src.as_os_str().as_bytes()).ok()?;
    let d = CString::new(dst.as_os_str().as_bytes()).ok()?;
    const RENAME_NOREPLACE: libc::c_uint = 1;
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            s.as_ptr(),
            libc::AT_FDCWD,
            d.as_ptr(),
            RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        Some(Ok(()))
    } else {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EEXIST) {
            Some(Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "Destination already exists",
            )))
        } else {
            None
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn atomic_rename_no_clobber(_src: &Path, _dst: &Path) -> Option<std::io::Result<()>> {
    None
}

/// Moves `src` to `dst` without overwriting an existing `dst`:
/// tries `hard_link` + `remove_file`, then OS atomic no-clobber rename (`renamex_np(RENAME_EXCL)`
/// on macOS / `renameat2(RENAME_NOREPLACE)` on Linux) for filesystems without hard links (e.g. exFAT).
fn move_temp_no_clobber(src: &Path, dst: &Path) -> std::io::Result<()> {
    match fs::hard_link(src, dst) {
        Ok(()) => {
            let _ = fs::remove_file(src);
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Err(err),
        Err(_) => {
            if let Some(res) = atomic_rename_no_clobber(src, dst) {
                return res;
            }
            if crate::fileops::path_exists(dst) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "Destination already exists",
                ));
            }
            rename_with_retry(src, dst)
        }
    }
}

type SourceSnapshot = (
    u64,
    Option<std::time::SystemTime>,
    Option<(u64, Option<std::time::SystemTime>)>,
);

fn source_snapshot(path: &Path) -> Option<SourceSnapshot> {
    let lm = fs::symlink_metadata(path).ok()?;
    let target = if lm.file_type().is_symlink() {
        fs::metadata(path)
            .ok()
            .map(|m| (m.len(), m.modified().ok()))
    } else {
        None
    };
    Some((lm.len(), lm.modified().ok(), target))
}

fn target_key(path: &Path) -> String {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        path.to_string_lossy().to_lowercase()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        path.to_string_lossy().into_owned()
    }
}

fn unique_unreserved_target(dir: &Path, file_name: &str, reserved: &HashSet<String>) -> PathBuf {
    let base = Path::new(file_name);
    let stem = base
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "file".into());
    let ext = base
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    for n in 1u32..100_000 {
        let name = if ext.is_empty() {
            format!("{stem}-{n}")
        } else {
            format!("{stem}-{n}.{ext}")
        };
        let cand = dir.join(name);
        if !crate::fileops::path_exists(&cand) && !reserved.contains(&target_key(&cand)) {
            return cand;
        }
    }
    crate::fileops::unique_target_path(dir, file_name, crate::fileops::SuffixStyle::Dash)
}

struct ConflictState {
    remembered: Option<ConvertConflictAction>,
    reserved: HashSet<String>,
}

struct ProgressState {
    completed: usize,
    bytes_saved: i64,
    active: Vec<(usize, String, f32, String)>,
}

impl ProgressState {
    fn emit_snapshot(
        &self,
        total: usize,
        fallback_name: &str,
        fallback_detail: &str,
        emit: &(impl Fn(ConvertEvent) + Send + Sync),
    ) {
        let in_flight: f32 = self
            .active
            .iter()
            .map(|(_, _, f, _)| f.clamp(0.0, 0.99))
            .sum();
        let (current_name, detail) = if self.active.len() > 1 {
            let shown: Vec<&str> = self
                .active
                .iter()
                .take(3)
                .map(|(_, n, _, _)| n.as_str())
                .collect();
            let suffix = if self.active.len() > 3 { ", …" } else { "" };
            (
                format!(
                    "Converting {} files… ({}{})",
                    self.active.len(),
                    shown.join(", "),
                    suffix
                ),
                format!("{} parallel workers", self.active.len()),
            )
        } else if let Some((_, name, _, det)) = self.active.first() {
            (name.clone(), det.clone())
        } else {
            (fallback_name.to_string(), fallback_detail.to_string())
        };
        emit(ConvertEvent::Progress {
            completed: self.completed,
            total,
            current_name,
            file_fraction: in_flight,
            detail,
            bytes_saved: self.bytes_saved,
        });
    }
}

#[derive(Default)]
struct BatchAccum {
    converted: usize,
    skipped: usize,
    failed: usize,
    cancelled: bool,
    total_input_bytes: u64,
    total_output_bytes: u64,
    first_error: Option<String>,
    skip_notes: Vec<(usize, String)>,
    replaced_paths: Vec<(usize, PathBuf, PathBuf)>,
    created_paths: Vec<(usize, PathBuf)>,
    undo_items: Vec<(usize, ConvertUndoItem)>,
}

/// Runs the planned batch conversion with safe temp encoding, post-metadata verification,
/// journaled in-place replacement, conflict handling, and optional per-phase parallelism.
#[allow(clippy::too_many_arguments)]
pub fn run_batch<G>(
    plan: &ConvertPlan,
    photo_cfg: &PhotoConfig,
    video_cfg: &VideoConfig,
    output_cfg: &OutputConfig,
    concurrency: ConvertConcurrency,
    open_folder: &Path,
    conflict_gate: &ConvertConflictGate,
    cancel: Arc<AtomicBool>,
    emit: impl Fn(ConvertEvent) + Send + Sync,
    make_guard: impl Fn(Vec<PathBuf>) -> G + Sync,
) -> ConvertSummary {
    run_batch_in(
        plan,
        photo_cfg,
        video_cfg,
        output_cfg,
        concurrency,
        open_folder,
        &crate::paths::data_dir(),
        conflict_gate,
        cancel,
        emit,
        make_guard,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_batch_in<G>(
    plan: &ConvertPlan,
    photo_cfg: &PhotoConfig,
    video_cfg: &VideoConfig,
    output_cfg: &OutputConfig,
    concurrency: ConvertConcurrency,
    open_folder: &Path,
    data_dir: &Path,
    conflict_gate: &ConvertConflictGate,
    cancel: Arc<AtomicBool>,
    emit: impl Fn(ConvertEvent) + Send + Sync,
    make_guard: impl Fn(Vec<PathBuf>) -> G + Sync,
) -> ConvertSummary {
    let journal = ConvertJournal::open(process_journal_path(data_dir));
    let total = plan.items.len();

    let accum = Mutex::new(BatchAccum::default());
    let progress = Mutex::new(ProgressState {
        completed: 0,
        bytes_saved: 0,
        active: Vec::new(),
    });
    let mut initial_reserved = HashSet::new();
    for item in &plan.items {
        if item.skip_reason.is_none() {
            initial_reserved.insert(target_key(&item.target));
        }
    }
    let conflict_state = Mutex::new(ConflictState {
        remembered: None,
        reserved: initial_reserved,
    });

    let mut photo_items: Vec<(usize, &PlannedConvertItem)> = Vec::new();
    let mut video_items: Vec<(usize, &PlannedConvertItem)> = Vec::new();

    for (idx, item) in plan.items.iter().enumerate() {
        if let Some(ref reason) = item.skip_reason {
            let file_name = item
                .entry
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            {
                let mut a = accum.lock().unwrap();
                a.skipped += 1;
                if a.skip_notes.len() < 12 {
                    a.skip_notes.push((idx, format!("{file_name}: {reason}")));
                }
            }
            let mut p = progress.lock().unwrap();
            p.completed += 1;
            p.emit_snapshot(total, &file_name, &format!("Skipped · {reason}"), &emit);
        } else if item.entry.video {
            video_items.push((idx, item));
        } else {
            photo_items.push((idx, item));
        }
    }

    let cores = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .max(1);

    let process_one = |idx: usize, item: &PlannedConvertItem, encode_threads: usize| {
        if cancel.load(Ordering::Relaxed) {
            accum.lock().unwrap().cancelled = true;
            return;
        }
        let file_name = item
            .entry
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let start_detail = if item.entry.video {
            "Encoding video…".to_string()
        } else {
            format!("Encoding {}…", photo_cfg.format.label())
        };

        {
            let mut p = progress.lock().unwrap();
            p.active
                .push((idx, file_name.clone(), 0.0, start_detail.clone()));
            p.emit_snapshot(total, &file_name, &start_detail, &emit);
        }

        let finish_item = |detail_override: Option<&str>, bytes_saved_delta: i64| {
            let mut p = progress.lock().unwrap();
            p.active.retain(|(i, _, _, _)| *i != idx);
            p.completed += 1;
            p.bytes_saved = p.bytes_saved.saturating_add(bytes_saved_delta);
            let fallback_buf;
            let detail = match detail_override {
                Some(d) => d,
                None => {
                    fallback_buf = format!("{} / {}", p.completed, total);
                    &fallback_buf
                }
            };
            p.emit_snapshot(total, &file_name, detail, &emit);
        };

        let mut target = item.target.clone();
        if let Some(parent) = target.parent()
            && let Err(err) = fs::create_dir_all(parent)
        {
            {
                let mut a = accum.lock().unwrap();
                a.failed += 1;
                if a.first_error.is_none() {
                    a.first_error = Some(format!("{file_name}: {err}"));
                }
            }
            finish_item(Some("Failed"), 0);
            return;
        }

        // Resolve disk collision under a shared lock so parallel workers never prompt
        // simultaneously or pick the same auto-renamed `-1` target (intentionally pauses
        // sibling workers while a conflict dialog is open, matching sequential UX).
        if !item.same_path_replace {
            let mut cs = conflict_state.lock().unwrap();
            if crate::fileops::path_exists(&target) {
                let action = match output_cfg.collision {
                    CollisionPolicy::AutoRename => ConvertConflictAction::Rename,
                    CollisionPolicy::Skip => ConvertConflictAction::Skip,
                    CollisionPolicy::Ask => {
                        if let Some(rem) = cs.remembered {
                            rem
                        } else {
                            let dir = target.parent().unwrap_or_else(|| Path::new("."));
                            let tname = target
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| file_name.clone());
                            let renamed = unique_unreserved_target(dir, &tname, &cs.reserved);
                            let renamed_name = renamed
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or(tname.clone());
                            let existing_size = fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
                            let remaining_count = {
                                let p = progress.lock().unwrap();
                                total.saturating_sub(p.completed + 1)
                            };
                            emit(ConvertEvent::Conflict(ConvertConflictPrompt {
                                file_name: tname,
                                target_path: target.to_string_lossy().into_owned(),
                                renamed_name,
                                existing_size,
                                incoming_size: item.original_size,
                                remaining_count,
                            }));
                            let Some(reply) = conflict_gate.wait(|| cancel.load(Ordering::Relaxed))
                            else {
                                accum.lock().unwrap().cancelled = true;
                                drop(cs);
                                let mut p = progress.lock().unwrap();
                                p.active.retain(|(i, _, _, _)| *i != idx);
                                return;
                            };
                            if reply.apply_to_all {
                                cs.remembered = Some(reply.action);
                            }
                            reply.action
                        }
                    }
                };
                match action {
                    ConvertConflictAction::Skip => {
                        drop(cs);
                        {
                            let mut a = accum.lock().unwrap();
                            a.skipped += 1;
                            if a.skip_notes.len() < 12 {
                                a.skip_notes.push((
                                    idx,
                                    format!("{file_name}: destination already exists"),
                                ));
                            }
                        }
                        finish_item(Some("Skipped · destination exists"), 0);
                        return;
                    }
                    ConvertConflictAction::Rename => {
                        let dir = target.parent().unwrap_or_else(|| Path::new("."));
                        let tname = target
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| file_name.clone());
                        target = unique_unreserved_target(dir, &tname, &cs.reserved);
                        cs.reserved.insert(target_key(&target));
                    }
                }
            }
        }

        let seq = idx as u64 + 1;
        let tmp_path = make_temp_sibling(&target, seq);
        let src_before = source_snapshot(&item.entry.path);
        let guard_paths = vec![item.entry.path.clone(), target.clone(), tmp_path.clone()];
        let _guard = make_guard(guard_paths);

        journal.begin(JournalEntry {
            id: seq,
            pid: std::process::id(),
            src: item.entry.path.clone(),
            tmp: tmp_path.clone(),
            target: target.clone(),
            stage: "encoding".into(),
        });

        let encode_result = encode_single_to_temp(
            item,
            &tmp_path,
            photo_cfg,
            video_cfg,
            output_cfg,
            encode_threads,
            &cancel,
            |frac, detail| {
                let mut p = progress.lock().unwrap();
                if let Some(slot) = p.active.iter_mut().find(|(i, _, _, _)| *i == idx) {
                    slot.2 = frac;
                    slot.3 = detail.clone();
                }
                p.emit_snapshot(total, &file_name, &detail, &emit);
            },
        );

        let baked_rotation = match encode_result {
            Ok(baked) => baked,
            Err(err) => {
                let _ = fs::remove_file(&tmp_path);
                journal.finish(seq);
                if cancel.load(Ordering::Relaxed) || err == "Cancelled" {
                    accum.lock().unwrap().cancelled = true;
                    let mut p = progress.lock().unwrap();
                    p.active.retain(|(i, _, _, _)| *i != idx);
                    return;
                }
                {
                    let mut a = accum.lock().unwrap();
                    a.failed += 1;
                    if a.first_error.is_none() {
                        a.first_error = Some(format!("{file_name}: {err}"));
                    }
                }
                finish_item(Some("Failed"), 0);
                return;
            }
        };

        let out_size = fs::metadata(&tmp_path).map(|m| m.len()).unwrap_or(0);
        if output_cfg.skip_if_larger && item.original_size > 0 && out_size >= item.original_size {
            let _ = fs::remove_file(&tmp_path);
            journal.finish(seq);
            {
                let mut a = accum.lock().unwrap();
                a.skipped += 1;
                if a.skip_notes.len() < 12 {
                    a.skip_notes.push((
                        idx,
                        format!(
                            "{file_name}: output ({}) was not smaller than original ({})",
                            crate::media::encode::format_bytes(out_size),
                            crate::media::encode::format_bytes(item.original_size)
                        ),
                    ));
                }
            }
            finish_item(Some("Skipped · output larger"), 0);
            return;
        }

        if cancel.load(Ordering::Relaxed) {
            let _ = fs::remove_file(&tmp_path);
            journal.finish(seq);
            accum.lock().unwrap().cancelled = true;
            let mut p = progress.lock().unwrap();
            p.active.retain(|(i, _, _, _)| *i != idx);
            return;
        }

        // For in-place replacement, verify the original was not modified externally while
        // encoding so we never destroy a newer version of the file.
        if output_cfg.mode.is_in_place() && source_snapshot(&item.entry.path) != src_before {
            let _ = fs::remove_file(&tmp_path);
            journal.finish(seq);
            {
                let mut a = accum.lock().unwrap();
                a.skipped += 1;
                if a.skip_notes.len() < 12 {
                    a.skip_notes.push((
                        idx,
                        format!("{file_name}: original file changed during conversion (skipped)"),
                    ));
                }
            }
            finish_item(Some("Skipped · changed externally"), 0);
            return;
        }

        let commit_res = commit_temp_file(
            item,
            &tmp_path,
            &target,
            output_cfg.mode,
            baked_rotation,
            data_dir,
            open_folder,
            &journal,
            seq,
        );

        journal.finish(seq);

        let (detail_override, bytes_saved_delta) = match commit_res {
            Ok(maybe_undo) => {
                let mut a = accum.lock().unwrap();
                a.converted += 1;
                a.total_input_bytes = a.total_input_bytes.saturating_add(item.original_size);
                a.total_output_bytes = a.total_output_bytes.saturating_add(out_size);
                if output_cfg.mode.is_in_place() {
                    a.replaced_paths
                        .push((idx, item.entry.path.clone(), target.clone()));
                } else {
                    a.created_paths.push((idx, target.clone()));
                }
                if let Some(undo_item) = maybe_undo {
                    a.undo_items.push((idx, undo_item));
                }
                (None, (item.original_size as i64) - (out_size as i64))
            }
            Err(err) => {
                let _ = fs::remove_file(&tmp_path);
                let mut a = accum.lock().unwrap();
                a.failed += 1;
                if a.first_error.is_none() {
                    a.first_error = Some(format!("{file_name}: {err}"));
                }
                (Some("Failed"), 0)
            }
        };

        finish_item(detail_override, bytes_saved_delta);
    };

    let run_phase = |items: &[(usize, &PlannedConvertItem)], requested_workers: usize| {
        if items.is_empty() {
            return;
        }
        if cancel.load(Ordering::Relaxed) {
            accum.lock().unwrap().cancelled = true;
            return;
        }
        let workers = requested_workers.max(1).min(items.len());
        let encode_threads = if workers > 1 {
            (cores / workers).max(1)
        } else {
            0
        };
        if workers <= 1 {
            for &(idx, item) in items {
                if cancel.load(Ordering::Relaxed) {
                    accum.lock().unwrap().cancelled = true;
                    break;
                }
                process_one(idx, item, 0);
            }
            return;
        }
        let queue = Mutex::new(VecDeque::from(items.to_vec()));
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| {
                    loop {
                        if cancel.load(Ordering::Relaxed) {
                            accum.lock().unwrap().cancelled = true;
                            break;
                        }
                        let next = queue.lock().unwrap().pop_front();
                        let Some((idx, item)) = next else { break };
                        process_one(idx, item, encode_threads);
                    }
                });
            }
        });
    };

    run_phase(&photo_items, concurrency.photo_workers);
    run_phase(&video_items, concurrency.video_workers);

    let mut a = accum.into_inner().unwrap();
    // Only report cancellation when at least one planned item did not reach a terminal
    // outcome (so a late Cancel pressed while the final item commits still reports complete).
    a.cancelled = (a.cancelled || cancel.load(Ordering::Relaxed))
        && (a.converted + a.skipped + a.failed < total);
    a.skip_notes.sort_by_key(|(idx, _)| *idx);
    a.replaced_paths.sort_by_key(|(idx, _, _)| *idx);
    a.created_paths.sort_by_key(|(idx, _)| *idx);
    a.undo_items.sort_by_key(|(idx, _)| *idx);

    let undo_items: Vec<ConvertUndoItem> = a.undo_items.into_iter().map(|(_, u)| u).collect();
    let summary = ConvertSummary {
        converted: a.converted,
        skipped: a.skipped,
        failed: a.failed,
        cancelled: a.cancelled,
        total_input_bytes: a.total_input_bytes,
        total_output_bytes: a.total_output_bytes,
        destination: output_cfg.destination.clone(),
        output_mode: output_cfg.mode,
        first_error: a.first_error,
        skip_notes: a.skip_notes.into_iter().map(|(_, s)| s).collect(),
        replaced_paths: a
            .replaced_paths
            .into_iter()
            .map(|(_, o, t)| (o, t))
            .collect(),
        created_paths: a.created_paths.into_iter().map(|(_, p)| p).collect(),
        undo: (!undo_items.is_empty()).then_some(ConvertUndoRecord { items: undo_items }),
    };

    emit(ConvertEvent::Done(summary.clone()));
    summary
}

/// Encodes one item to `tmp_path`, applies metadata + timestamps, and verifies readability.
/// Returns `Ok(baked_rotation)` indicating whether Ibis's local rotation was baked into pixels.
#[allow(clippy::too_many_arguments)]
fn encode_single_to_temp(
    item: &PlannedConvertItem,
    tmp_path: &Path,
    photo_cfg: &PhotoConfig,
    video_cfg: &VideoConfig,
    output_cfg: &OutputConfig,
    encode_threads: usize,
    cancel: &Arc<AtomicBool>,
    mut on_progress: impl FnMut(f32, String),
) -> Result<bool, String> {
    if item.entry.video {
        let total_dur = video::probe_duration_secs(&item.entry).unwrap_or(0.0);
        video::encode_video_with_threads(
            &item.entry.path,
            tmp_path,
            video_cfg,
            output_cfg.preserve_metadata,
            None,
            encode_threads,
            cancel,
            |prog| {
                let frac = if total_dur > 0.1 {
                    (prog.out_time_secs / total_dur).clamp(0.0, 0.99) as f32
                } else {
                    0.0
                };
                let speed = if prog.speed.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", prog.speed)
                };
                on_progress(frac, format!("Encoding video{speed}"));
            },
        )?;
        let container = if video_cfg
            .codec
            .compatible_with_container(video_cfg.container)
        {
            video_cfg.container
        } else {
            video_cfg.codec.default_container()
        };
        if output_cfg.preserve_metadata {
            // Best-effort QuickTime/Keys follow-up for MP4/MOV; FFmpeg already copied container tags.
            let _ = metadata::copy_video_metadata(&item.entry.path, tmp_path, container);
        }
        video::verify_encoded_video(tmp_path, (total_dur > 2.0).then_some(total_dur))?;
        copy_file_permissions(&item.entry.path, tmp_path);
        if output_cfg.preserve_metadata {
            let _ = metadata::preserve_timestamps(&item.entry.path, tmp_path);
        }
        Ok(false)
    } else {
        let gen_counter = Arc::new(AtomicU64::new(0));
        let cancel_flag = cancel.clone();
        let gen_watcher = gen_counter.clone();
        let done = Arc::new(AtomicBool::new(false));
        let done_watcher = done.clone();
        // Bridge AtomicBool cancellation into decoder's generation Cancellation.
        let bridge = std::thread::spawn(move || {
            while !done_watcher.load(Ordering::Relaxed) {
                if cancel_flag.load(Ordering::Relaxed) {
                    gen_watcher.store(1, Ordering::Relaxed);
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        });
        let dec_cancel = Cancellation {
            generation: gen_counter,
            id: 0,
        };
        let encoded_res = photo::encode_entry_with_threads(
            &item.entry,
            item.edit.rotation,
            photo_cfg,
            output_cfg.preserve_metadata,
            encode_threads,
            &dec_cancel,
        );
        done.store(true, Ordering::Relaxed);
        let _ = bridge.join();
        let encoded = encoded_res?;

        write_temp_file_exclusive(tmp_path, &encoded.bytes)
            .map_err(|e| format!("Could not write temporary output: {e}"))?;

        if output_cfg.preserve_metadata {
            metadata::copy_photo_metadata(
                &item.entry.path,
                tmp_path,
                photo_cfg.format,
                (encoded.width, encoded.height),
                encoded.resized,
                encoded.lossless_jpeg_transcoded,
                encoded.preserved_high_bit_depth,
            )?;
        }
        let expected_dims = if encoded.width > 0 && encoded.height > 0 {
            Some((encoded.width, encoded.height))
        } else {
            None
        };
        photo::verify_encoded_photo(tmp_path, photo_cfg.format, expected_dims)?;
        copy_file_permissions(&item.entry.path, tmp_path);
        if output_cfg.preserve_metadata {
            let _ = metadata::preserve_timestamps(&item.entry.path, tmp_path);
        }
        let baked = photo_cfg.bake_rotation
            && !encoded.lossless_jpeg_transcoded
            && item.edit.rotation.rem_euclid(4) != 0;
        Ok(baked)
    }
}

#[allow(clippy::too_many_arguments)]
fn commit_temp_file(
    item: &PlannedConvertItem,
    tmp_path: &Path,
    target: &Path,
    mode: OutputMode,
    baked_rotation: bool,
    data_dir: &Path,
    open_folder: &Path,
    journal: &ConvertJournal,
    seq: u64,
) -> Result<Option<ConvertUndoItem>, String> {
    let src = &item.entry.path;
    let target_size = fs::metadata(tmp_path).map(|m| m.len()).unwrap_or(0);

    match mode {
        OutputMode::SaveToFolder => {
            move_temp_no_clobber(tmp_path, target)
                .map_err(|e| format!("Could not finalize output: {e}"))?;
            migrate_ibis_records_in(data_dir, src, target, true);
            if baked_rotation {
                reset_rotation_in(data_dir, target);
            }
            Ok(None)
        }
        OutputMode::InPlaceTrash => {
            let target_sha256 = file_sha256(tmp_path)
                .map_err(|e| format!("Could not hash converted output: {e}"))?;
            if item.same_path_replace {
                journal.set_stage(seq, "trashing_src");
                let trashed = file_actions::trash_file(src)
                    .map_err(|e| format!("Could not move original to Trash: {e}"))?;
                journal.set_stage(seq, "trashed_src");
                if let Err(err) = move_temp_no_clobber(tmp_path, target) {
                    // Roll back: restore original from Trash so nothing is lost.
                    if !trashed.is_empty() {
                        let _ = file_actions::undo(trashed);
                    }
                    return Err(format!("Could not move converted file into place: {err}"));
                }
                if src != target {
                    // Case-only rename (e.g. IMG.JPG -> IMG.jpg): migrate path-hashed records!
                    migrate_ibis_records_in(data_dir, src, target, false);
                }
                if baked_rotation {
                    reset_rotation_in(data_dir, target);
                }
                Ok((!trashed.is_empty()).then(|| ConvertUndoItem {
                    source: src.clone(),
                    target: target.to_path_buf(),
                    target_size,
                    target_sha256,
                    trashed,
                    original_entry: item.entry.clone(),
                    original_edit: Some(item.edit.clone()),
                    folder: open_folder.to_path_buf(),
                }))
            } else {
                move_temp_no_clobber(tmp_path, target)
                    .map_err(|e| format!("Could not move converted file into place: {e}"))?;
                journal.set_stage(seq, "trashing_src");
                let trashed = match file_actions::trash_file(src) {
                    Ok(t) => t,
                    Err(err) => {
                        // Never leave duplicate / partial state if Trash fails (e.g. SMB volume).
                        let _ = fs::remove_file(target);
                        return Err(format!("Could not move original to Trash: {err}"));
                    }
                };
                migrate_ibis_records_in(data_dir, src, target, false);
                if baked_rotation {
                    reset_rotation_in(data_dir, target);
                }
                Ok((!trashed.is_empty()).then(|| ConvertUndoItem {
                    source: src.clone(),
                    target: target.to_path_buf(),
                    target_size,
                    target_sha256,
                    trashed,
                    original_entry: item.entry.clone(),
                    original_edit: Some(item.edit.clone()),
                    folder: open_folder.to_path_buf(),
                }))
            }
        }
        OutputMode::InPlaceDelete => {
            if item.same_path_replace {
                rename_with_retry(tmp_path, target)
                    .map_err(|e| format!("Could not replace original file: {e}"))?;
                if src != target {
                    migrate_ibis_records_in(data_dir, src, target, false);
                }
                if baked_rotation {
                    reset_rotation_in(data_dir, target);
                }
            } else {
                move_temp_no_clobber(tmp_path, target)
                    .map_err(|e| format!("Could not move converted file into place: {e}"))?;
                // Remove original BEFORE migrating records; if removal fails, roll back `target`
                // so neither file is orphaned and the original keeps its ratings/edits intact.
                if let Err(err) = fs::remove_file(src) {
                    let _ = fs::remove_file(target);
                    return Err(format!("Could not delete original file: {err}"));
                }
                migrate_ibis_records_in(data_dir, src, target, false);
                if baked_rotation {
                    reset_rotation_in(data_dir, target);
                }
            }
            Ok(None)
        }
    }
}

fn reset_rotation_in(data_dir: &Path, path: &Path) {
    let dest = data_dir.join(format!("{}.json", records::key(path)));
    let Ok(bytes) = fs::read(&dest) else {
        return;
    };
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return;
    };
    if value.is_object() {
        value["rotation"] = serde_json::json!(0);
        let tmp = dest.with_extension(format!("{}.tmp", std::process::id()));
        if fs::write(&tmp, value.to_string()).is_ok() {
            let _ = fs::rename(tmp, dest);
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct UndoConvertResult {
    pub restored: usize,
    pub skipped: usize,
    pub failed: usize,
    pub first_error: Option<String>,
    pub removed_targets: Vec<PathBuf>,
    pub restored_entries: Vec<(ImageEntry, Option<Edit>, PathBuf)>,
    pub remaining: Vec<ConvertUndoItem>,
}

/// Safely undoes an In-Place Trash conversion batch:
/// verifies each converted file matches its recorded SHA-256, moves it aside so the original
/// path is vacant (required on macOS), restores the original from Trash, restores its edit record,
/// and only deletes the converted file once restore succeeds.
pub fn undo_convert<G>(
    record: &ConvertUndoRecord,
    make_guard: impl Fn(Vec<PathBuf>) -> G,
) -> UndoConvertResult {
    undo_convert_in(record, &crate::paths::data_dir(), make_guard)
}

pub fn undo_convert_in<G>(
    record: &ConvertUndoRecord,
    data_dir: &Path,
    make_guard: impl Fn(Vec<PathBuf>) -> G,
) -> UndoConvertResult {
    let journal = ConvertJournal::open(process_journal_path(data_dir));
    let mut res = UndoConvertResult::default();
    for (idx, item) in record.items.iter().rev().enumerate() {
        let _guard = make_guard(vec![item.source.clone(), item.target.clone()]);

        // Verify the converted output hasn't been externally modified before removing it.
        let meta = match fs::symlink_metadata(&item.target) {
            Ok(m) if !m.is_symlink() && m.len() == item.target_size => m,
            _ => {
                res.skipped += 1;
                res.remaining.push(item.clone());
                continue;
            }
        };
        let _ = meta;
        if file_sha256(&item.target).ok() != Some(item.target_sha256) {
            res.skipped += 1;
            res.remaining.push(item.clone());
            continue;
        }

        // Move converted file aside first so `item.source` is vacant for Trash restore,
        // journaling the move so a crash cannot leave the converted file stranded.
        let undo_seq = 90_000 + idx as u64;
        let aside = make_temp_sibling(&item.target, undo_seq);
        journal.begin(JournalEntry {
            id: undo_seq,
            pid: std::process::id(),
            src: item.source.clone(),
            tmp: aside.clone(),
            target: item.target.clone(),
            stage: "undo_aside".into(),
        });
        if let Err(err) = rename_with_retry(&item.target, &aside) {
            journal.finish(undo_seq);
            res.failed += 1;
            if res.first_error.is_none() {
                res.first_error = Some(err.to_string());
            }
            res.remaining.push(item.clone());
            continue;
        }

        let restore_result = if item.trashed.is_empty() {
            Err("Trash restore metadata unavailable for this item".into())
        } else {
            file_actions::undo(item.trashed.clone()).and_then(|()| {
                if crate::fileops::path_exists(&item.source) {
                    Ok(())
                } else {
                    Err("Original file did not reappear after Trash restore".into())
                }
            })
        };

        match restore_result {
            Ok(()) => {
                let _ = fs::remove_file(&aside);
                journal.finish(undo_seq);
                if item.source != item.target {
                    migrate_ibis_records_in(data_dir, &item.target, &item.source, false);
                }
                if let Some(ref orig_edit) = item.original_edit {
                    let dest = data_dir.join(format!("{}.json", records::key(&item.source)));
                    let _ = fs::create_dir_all(data_dir);
                    let mut value: serde_json::Value = fs::read(&dest)
                        .ok()
                        .and_then(|b| serde_json::from_slice(&b).ok())
                        .unwrap_or_else(|| serde_json::json!({}));
                    if !value.is_object() {
                        value = serde_json::json!({});
                    }
                    value["rating"] = serde_json::json!(orig_edit.rating);
                    value["rejected"] = serde_json::json!(orig_edit.rejected);
                    value["rotation"] = serde_json::json!(orig_edit.rotation);
                    let tmp = dest.with_extension(format!("{}.tmp", std::process::id()));
                    if fs::write(&tmp, value.to_string()).is_ok() {
                        let _ = fs::rename(tmp, dest);
                    }
                }
                res.restored += 1;
                res.removed_targets.push(item.target.clone());
                res.restored_entries.push((
                    item.original_entry.clone(),
                    item.original_edit.clone(),
                    item.folder.clone(),
                ));
            }
            Err(err) => {
                // Restore converted file back so user never loses both files!
                let _ = rename_with_retry(&aside, &item.target);
                journal.finish(undo_seq);
                res.failed += 1;
                if res.first_error.is_none() {
                    res.first_error = Some(err);
                }
                res.remaining.push(item.clone());
            }
        }
    }
    res.remaining.reverse();
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::convert::plan::build_plan;
    use crate::media::encode::{PhotoFormat, SpeedPreset};
    use std::collections::HashMap;

    #[test]
    fn save_to_folder_and_in_place_delete_work_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        let out_dir = dir.path().join("out");
        let data_dir = dir.path().join("data");
        fs::create_dir_all(&src_dir).unwrap();
        let src_jpg = src_dir.join("sample.jpg");
        fs::copy(crate::test_image("common/sample.jpg"), &src_jpg).unwrap();

        let entry = crate::media::inspect_file(&src_jpg, crate::media::ExifDecoder::Auto, false);
        let all = vec![entry.clone()];
        let photo_cfg = PhotoConfig {
            format: PhotoFormat::Webp,
            quality: 80,
            speed: SpeedPreset::Fast,
            ..PhotoConfig::default()
        };

        // 1. Save to folder
        let output_save = OutputConfig {
            mode: OutputMode::SaveToFolder,
            destination: out_dir.clone(),
            preserve_metadata: true,
            ..OutputConfig::default()
        };
        let plan = build_plan(
            std::slice::from_ref(&src_jpg),
            &all,
            &HashMap::new(),
            &HashMap::new(),
            false,
            &src_dir,
            &photo_cfg,
            &VideoConfig::default(),
            &output_save,
            true,
            true,
        );
        let gate = ConvertConflictGate::new();
        let summary = run_batch_in(
            &plan,
            &photo_cfg,
            &VideoConfig::default(),
            &output_save,
            ConvertConcurrency::default(),
            &src_dir,
            &data_dir,
            &gate,
            Arc::new(AtomicBool::new(false)),
            |_| {},
            |_| (),
        );
        assert_eq!(summary.converted, 1);
        assert_eq!(summary.failed, 0);
        assert!(src_jpg.is_file());
        assert!(out_dir.join("sample.webp").is_file());

        // 2. In-place delete immediately (different extension -> removes original right away)
        let output_del = OutputConfig {
            mode: OutputMode::InPlaceDelete,
            preserve_metadata: false,
            skip_if_larger: false,
            ..OutputConfig::default()
        };
        let plan_del = build_plan(
            std::slice::from_ref(&src_jpg),
            &all,
            &HashMap::new(),
            &HashMap::new(),
            false,
            &src_dir,
            &photo_cfg,
            &VideoConfig::default(),
            &output_del,
            true,
            true,
        );
        let summary_del = run_batch_in(
            &plan_del,
            &photo_cfg,
            &VideoConfig::default(),
            &output_del,
            ConvertConcurrency::default(),
            &src_dir,
            &data_dir,
            &gate,
            Arc::new(AtomicBool::new(false)),
            |_| {},
            |_| (),
        );
        assert_eq!(summary_del.converted, 1);
        assert!(!src_jpg.exists());
        assert!(src_dir.join("sample.webp").is_file());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let priv_src = src_dir.join("private.jpg");
            fs::copy(crate::test_image("common/sample.jpg"), &priv_src).unwrap();
            fs::set_permissions(&priv_src, fs::Permissions::from_mode(0o600)).unwrap();
            let priv_entry =
                crate::media::inspect_file(&priv_src, crate::media::ExifDecoder::Auto, false);
            let priv_all = vec![priv_entry];
            let priv_plan = build_plan(
                std::slice::from_ref(&priv_src),
                &priv_all,
                &HashMap::new(),
                &HashMap::new(),
                false,
                &src_dir,
                &photo_cfg,
                &VideoConfig::default(),
                &output_del,
                true,
                true,
            );
            let priv_summary = run_batch_in(
                &priv_plan,
                &photo_cfg,
                &VideoConfig::default(),
                &output_del,
                ConvertConcurrency::default(),
                &src_dir,
                &data_dir,
                &gate,
                Arc::new(AtomicBool::new(false)),
                |_| {},
                |_| (),
            );
            assert_eq!(priv_summary.converted, 1);
            let out_webp = src_dir.join("private.webp");
            let mode = fs::metadata(&out_webp).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "private 0600 permissions must be preserved");
        }
    }

    #[test]
    fn parallel_photo_batch_converts_all_files_deterministically() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        let out_dir = dir.path().join("out");
        let data_dir = dir.path().join("data");
        fs::create_dir_all(&src_dir).unwrap();

        let mut paths = Vec::new();
        let mut all = Vec::new();
        for i in 0..4 {
            let p = src_dir.join(format!("img_{i}.jpg"));
            fs::copy(crate::test_image("common/sample.jpg"), &p).unwrap();
            let entry = crate::media::inspect_file(&p, crate::media::ExifDecoder::Auto, false);
            paths.push(p);
            all.push(entry);
        }

        let photo_cfg = PhotoConfig {
            format: PhotoFormat::Webp,
            quality: 80,
            speed: SpeedPreset::Fast,
            ..PhotoConfig::default()
        };
        let output_save = OutputConfig {
            mode: OutputMode::SaveToFolder,
            destination: out_dir.clone(),
            preserve_metadata: false,
            ..OutputConfig::default()
        };
        let plan = build_plan(
            &paths,
            &all,
            &HashMap::new(),
            &HashMap::new(),
            false,
            &src_dir,
            &photo_cfg,
            &VideoConfig::default(),
            &output_save,
            true,
            true,
        );
        let gate = ConvertConflictGate::new();
        let summary = run_batch_in(
            &plan,
            &photo_cfg,
            &VideoConfig::default(),
            &output_save,
            ConvertConcurrency {
                photo_workers: 3,
                video_workers: 1,
            },
            &src_dir,
            &data_dir,
            &gate,
            Arc::new(AtomicBool::new(false)),
            |_| {},
            |_| (),
        );
        assert_eq!(summary.converted, 4);
        assert_eq!(summary.failed, 0);
        assert_eq!(summary.created_paths.len(), 4);
        for (i, created) in summary.created_paths.iter().enumerate() {
            assert!(created.is_file());
            assert_eq!(
                created.file_name().unwrap().to_string_lossy(),
                format!("img_{i}.webp"),
                "created paths should be sorted deterministically by plan order"
            );
        }
    }
}
