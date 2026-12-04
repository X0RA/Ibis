//! Exact byte-for-byte and perceptual (63-bit DCT pHash) duplicate scanning,
//! instant live regrouping, and smart selection presets.

pub mod phash;
pub mod presets;
pub mod ui;
pub use presets::*;

use crate::{
    app::library::records as catalog,
    media::{ImageEntry, decoder::is_raw},
};
use phash::{
    ComputedSignature, MAX_SIMILAR_DISTANCE, MediaSignature, PhashCache, aspect_ratios_compatible,
    display_dimensions_with_video_rotation, duration_candidate_indices, hash_photo, hash_video,
    resolve_video_duration, similarity_percent, video_pair_match_stats,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

const PARTIAL_CHUNK: u64 = 64 * 1024;
const FULL_HASH_BUFFER: usize = 256 * 1024;
const MAX_EDGES_PER_NODE: usize = 64;
const MAX_CONCURRENT_RAW_DECODES: usize = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DuplicateModeKind {
    #[default]
    Exact,
    Similar,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScanScopeKind {
    #[default]
    EntireFolder,
    Filtered,
    Selection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SimilarOptions {
    /// Maximum 63-bit Hamming distance (`0..=MAX_SIMILAR_DISTANCE`).
    pub max_distance: u32,
    /// Ignore RAW + JPEG/HEIC/HIF sibling pairs in the same folder.
    pub ignore_raw_pairs: bool,
    /// Require display aspect ratios within ±15%.
    pub ignore_different_aspect_ratios: bool,
    /// Include video multi-frame similarity matching.
    pub include_videos: bool,
}

impl Default for SimilarOptions {
    fn default() -> Self {
        Self {
            max_distance: phash::DEFAULT_SIMILAR_DISTANCE,
            ignore_raw_pairs: true,
            ignore_different_aspect_ratios: true,
            include_videos: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanStage {
    Sizes,
    PartialHash,
    FullHash,
    HashingPhotos,
    HashingVideos,
    Grouping,
}

#[derive(Clone, Debug)]
pub struct DuplicateProgress {
    pub stage: ScanStage,
    pub completed: usize,
    pub total: usize,
}

#[derive(Clone, Debug)]
pub struct DuplicateGroup {
    pub id: usize,
    #[allow(dead_code)]
    pub hash_hex: String,
    /// True when every file in this group is proven byte-identical via SHA-256.
    pub exact: bool,
    /// Worst pairwise similarity percentage across the group (`100` for exact groups).
    pub min_similarity_pct: u8,
    /// Reference file size (uniform size in Exact mode, max member size in Similar mode).
    pub size: u64,
    /// Per-file byte sizes so variable-size Similar groups compute accurate totals.
    pub file_sizes: HashMap<PathBuf, u64>,
    pub paths: Vec<PathBuf>,
}

impl DuplicateGroup {
    pub fn file_size(&self, path: &Path) -> u64 {
        self.file_sizes.get(path).copied().unwrap_or(self.size)
    }

    pub fn reclaimable_bytes(&self) -> u64 {
        if self.paths.len() < 2 {
            return 0;
        }
        if self.exact {
            return self
                .size
                .saturating_mul(self.paths.len().saturating_sub(1) as u64);
        }
        let mut total = 0u64;
        let mut largest = 0u64;
        for path in &self.paths {
            let sz = self.file_size(path);
            total = total.saturating_add(sz);
            largest = largest.max(sz);
        }
        total.saturating_sub(largest)
    }
}

#[derive(Clone, Debug)]
pub struct DuplicateReport {
    pub mode: DuplicateModeKind,
    pub groups: Vec<DuplicateGroup>,
    pub path_snapshots: HashMap<PathBuf, (u64, Option<SystemTime>)>,
    pub scanned_files: usize,
    pub cancelled: bool,
    pub warnings: Vec<String>,
}

impl Default for DuplicateReport {
    fn default() -> Self {
        Self {
            mode: DuplicateModeKind::Exact,
            groups: Vec::new(),
            path_snapshots: HashMap::new(),
            scanned_files: 0,
            cancelled: false,
            warnings: Vec::new(),
        }
    }
}

impl DuplicateReport {
    pub fn total_duplicate_files(&self) -> usize {
        self.groups.iter().map(|g| g.paths.len()).sum()
    }

    pub fn total_reclaimable_bytes(&self) -> u64 {
        self.groups
            .iter()
            .map(DuplicateGroup::reclaimable_bytes)
            .fold(0u64, u64::saturating_add)
    }

    #[cfg(test)]
    pub fn rename_path(&mut self, source: &Path, target: &Path) {
        let mut map = HashMap::with_capacity(1);
        map.insert(source.to_path_buf(), target.to_path_buf());
        self.rename_paths(&map);
    }

    /// Single-pass batch rename so chained/swapped moves (`A -> B`, `B -> C`) never collide.
    pub fn rename_paths(&mut self, moves: &HashMap<PathBuf, PathBuf>) {
        if moves.is_empty() {
            return;
        }
        let moved_snaps: Vec<_> = moves
            .iter()
            .filter_map(|(src, dst)| self.path_snapshots.remove(src).map(|v| (dst.clone(), v)))
            .collect();
        for (dst, v) in moved_snaps {
            self.path_snapshots.insert(dst, v);
        }
        for group in &mut self.groups {
            for p in &mut group.paths {
                if let Some(target) = moves.get(p.as_path()) {
                    *p = target.clone();
                }
            }
            let moved_sizes: Vec<_> = moves
                .iter()
                .filter_map(|(src, dst)| group.file_sizes.remove(src).map(|v| (dst.clone(), v)))
                .collect();
            for (dst, v) in moved_sizes {
                group.file_sizes.insert(dst, v);
            }
        }
    }

    pub fn prune_removed(&mut self, removed: &HashSet<PathBuf>) {
        if removed.is_empty() {
            return;
        }
        for p in removed {
            self.path_snapshots.remove(p);
        }
        for group in &mut self.groups {
            group.paths.retain(|p| !removed.contains(p));
            group.file_sizes.retain(|p, _| !removed.contains(p));
        }
        self.groups.retain(|g| g.paths.len() >= 2);
        for (idx, group) in self.groups.iter_mut().enumerate() {
            group.id = idx + 1;
        }
    }

    /// Reconciles duplicate groups against current disk state: prunes any path that was removed
    /// or whose file size or modification time changed since the duplicate scan.
    pub fn prune_stale_or_removed(&mut self, valid_existing: &HashSet<&Path>) -> usize {
        let mut stale = HashSet::new();
        for group in &self.groups {
            for path in &group.paths {
                if !valid_existing.contains(path.as_path()) || !self.path_matches_snapshot(path) {
                    stale.insert(path.clone());
                }
            }
        }
        let count = stale.len();
        self.prune_removed(&stale);
        count
    }

    /// Returns any paths in `paths` whose current file size or modification time no longer
    /// matches the snapshot captured during the duplicate scan.
    #[cfg(test)]
    pub fn find_changed_paths(&self, paths: &[PathBuf]) -> Vec<PathBuf> {
        paths
            .iter()
            .filter(|p| !self.path_matches_snapshot(p))
            .cloned()
            .collect()
    }

    /// Revalidates BOTH selected files AND unselected keepers in every group touched by
    /// `selected`, so removing `B` never proceeds silently if its keeper `A` was deleted
    /// or modified externally after the scan.
    pub fn find_changed_paths_in_affected_groups(&self, selected: &[PathBuf]) -> Vec<PathBuf> {
        let selected_set: HashSet<&Path> = selected.iter().map(PathBuf::as_path).collect();
        let mut checked = HashSet::new();
        let mut changed = Vec::new();
        for group in &self.groups {
            if group
                .paths
                .iter()
                .any(|p| selected_set.contains(p.as_path()))
            {
                for p in &group.paths {
                    if checked.insert(p.as_path()) && !self.path_matches_snapshot(p) {
                        changed.push(p.clone());
                    }
                }
            }
        }
        for p in selected {
            if checked.insert(p.as_path()) && !self.path_matches_snapshot(p) {
                changed.push(p.clone());
            }
        }
        changed
    }

    /// Returns the number of groups that would lose EVERY file if `selected` is trashed,
    /// along with the total number of files belonging to those fully-selected groups.
    pub fn groups_losing_all_files(&self, selected: &HashSet<PathBuf>) -> (usize, usize) {
        let mut groups = 0usize;
        let mut files = 0usize;
        for g in &self.groups {
            if g.paths.len() >= 2 && g.paths.iter().all(|p| selected.contains(p)) {
                groups += 1;
                files += g.paths.len();
            }
        }
        (groups, files)
    }

    /// Captures `(size, mtime)` snapshots for EVERY path (selected + unselected keepers) in
    /// every group touched by `selected`, so a delayed confirmation can verify that no
    /// keeper vanished or changed while the dialog was open (even if the watcher pruned a
    /// group down to a singleton in the meantime).
    pub fn affected_group_snapshots(
        &self,
        selected: &[PathBuf],
    ) -> HashMap<PathBuf, (u64, Option<SystemTime>)> {
        let selected_set: HashSet<&Path> = selected.iter().map(PathBuf::as_path).collect();
        let mut out = HashMap::new();
        for group in &self.groups {
            if group
                .paths
                .iter()
                .any(|p| selected_set.contains(p.as_path()))
            {
                for p in &group.paths {
                    if let Some(&snap) = self.path_snapshots.get(p) {
                        out.insert(p.clone(), snap);
                    }
                }
            }
        }
        for p in selected {
            if let Some(&snap) = self.path_snapshots.get(p) {
                out.insert(p.clone(), snap);
            }
        }
        out
    }

    pub fn path_matches_expected_snapshot(
        path: &Path,
        expected_size: u64,
        expected_mtime: Option<SystemTime>,
    ) -> bool {
        let Ok(meta) = fs::metadata(path) else {
            return false;
        };
        if !meta.is_file() || meta.len() != expected_size {
            return false;
        }
        if let Some(expected) = expected_mtime
            && meta.modified().ok() != Some(expected)
        {
            return false;
        }
        true
    }

    fn path_matches_snapshot(&self, path: &Path) -> bool {
        let Some(&(expected_size, expected_mtime)) = self.path_snapshots.get(path) else {
            return false;
        };
        Self::path_matches_expected_snapshot(path, expected_size, expected_mtime)
    }
}

/// Scan `paths` for exact byte-for-byte duplicate files using a 3-stage pipeline:
/// 1. Group by file size (skipping non-files and 0-byte files).
/// 2. Compute a partial SHA-256 hash (first, middle, and last 64 KiB) for size collisions.
/// 3. Stream a full SHA-256 hash only for partial-hash collisions.
pub fn scan_duplicates(
    paths: &[PathBuf],
    is_cancelled: impl Fn() -> bool + Sync,
    mut on_progress: impl FnMut(DuplicateProgress) + Send,
) -> DuplicateReport {
    let mut report = DuplicateReport {
        mode: DuplicateModeKind::Exact,
        ..Default::default()
    };
    if paths.is_empty() {
        return report;
    }

    // Stage 1: File sizes
    let total_paths = paths.len();
    on_progress(DuplicateProgress {
        stage: ScanStage::Sizes,
        completed: 0,
        total: total_paths,
    });

    let mut seen_paths: HashSet<&Path> = HashSet::with_capacity(total_paths);
    let mut by_size: HashMap<u64, Vec<PathBuf>> = HashMap::new();

    for (idx, path) in paths.iter().enumerate() {
        if is_cancelled() {
            report.cancelled = true;
            return report;
        }
        if seen_paths.insert(path.as_path()) {
            match fs::metadata(path) {
                Ok(meta) => {
                    if meta.is_file() {
                        let size = meta.len();
                        if size > 0 {
                            report.scanned_files += 1;
                            by_size.entry(size).or_default().push(path.clone());
                        }
                    }
                }
                Err(err) => {
                    report.warnings.push(format!("{}: {err}", path.display()));
                }
            }
        }
        on_progress(DuplicateProgress {
            stage: ScanStage::Sizes,
            completed: idx + 1,
            total: total_paths,
        });
    }

    let mut partial_candidates: Vec<(u64, PathBuf)> = Vec::new();
    for (size, bucket) in by_size {
        if bucket.len() >= 2 {
            for path in bucket {
                partial_candidates.push((size, path));
            }
        }
    }

    if partial_candidates.is_empty() {
        return report;
    }

    // Stage 2: Partial hash (first + middle + last 64 KiB) in parallel.
    // Files <= 192 KiB are read completely and hashed with ordinary SHA-256 directly so Stage 3
    // never re-reads them.
    let partial_total = partial_candidates.len();
    on_progress(DuplicateProgress {
        stage: ScanStage::PartialHash,
        completed: 0,
        total: partial_total,
    });

    let mut by_partial: HashMap<(u64, [u8; 32], bool), Vec<PathBuf>> = HashMap::new();
    let io_workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(1, 4)
        .min(partial_total.max(1));

    if io_workers <= 1 || partial_total < 8 {
        let mut partial_buf = vec![0u8; PARTIAL_CHUNK as usize];
        for (idx, (size, path)) in partial_candidates.into_iter().enumerate() {
            if is_cancelled() {
                report.cancelled = true;
                return report;
            }
            match partial_hash(&path, size, &mut partial_buf) {
                Ok((digest, is_full)) => {
                    by_partial
                        .entry((size, digest, is_full))
                        .or_default()
                        .push(path);
                }
                Err(err) => {
                    report.warnings.push(format!("{}: {err}", path.display()));
                }
            }
            on_progress(DuplicateProgress {
                stage: ScanStage::PartialHash,
                completed: idx + 1,
                total: partial_total,
            });
        }
    } else {
        let next_idx = AtomicUsize::new(0);
        let done_count = AtomicUsize::new(0);
        let cancelled_flag = AtomicBool::new(false);
        type PartialHashResult = (u64, PathBuf, io::Result<([u8; 32], bool)>);
        let results_mutex: Mutex<Vec<PartialHashResult>> =
            Mutex::new(Vec::with_capacity(partial_total));
        let progress_mutex = Mutex::new(&mut on_progress);
        let cancel_ref = &is_cancelled;
        std::thread::scope(|scope| {
            for _ in 0..io_workers {
                scope.spawn(|| {
                    let mut buf = vec![0u8; PARTIAL_CHUNK as usize];
                    loop {
                        if cancelled_flag.load(Ordering::Relaxed) || cancel_ref() {
                            cancelled_flag.store(true, Ordering::Relaxed);
                            break;
                        }
                        let i = next_idx.fetch_add(1, Ordering::Relaxed);
                        if i >= partial_candidates.len() {
                            break;
                        }
                        let (size, ref path) = partial_candidates[i];
                        let res = partial_hash(path, size, &mut buf);
                        results_mutex
                            .lock()
                            .unwrap()
                            .push((size, path.clone(), res));
                        let mut cb = progress_mutex.lock().unwrap();
                        let done = done_count.fetch_add(1, Ordering::Relaxed) + 1;
                        if done == partial_total || done.is_multiple_of(8) {
                            cb(DuplicateProgress {
                                stage: ScanStage::PartialHash,
                                completed: done,
                                total: partial_total,
                            });
                        }
                    }
                });
            }
        });
        if cancelled_flag.load(Ordering::Relaxed) || is_cancelled() {
            report.cancelled = true;
            return report;
        }
        for (size, path, res) in results_mutex.into_inner().unwrap() {
            match res {
                Ok((digest, is_full)) => {
                    by_partial
                        .entry((size, digest, is_full))
                        .or_default()
                        .push(path);
                }
                Err(err) => {
                    report.warnings.push(format!("{}: {err}", path.display()));
                }
            }
        }
    }

    let mut by_full: HashMap<(u64, [u8; 32]), Vec<PathBuf>> = HashMap::new();
    let mut full_candidates: Vec<PathBuf> = Vec::new();
    for ((size, digest, is_full), bucket) in by_partial {
        if bucket.len() >= 2 {
            if is_full {
                by_full.entry((size, digest)).or_default().extend(bucket);
            } else {
                full_candidates.extend(bucket);
            }
        }
    }

    if !full_candidates.is_empty() {
        // Stage 3: Full SHA-256 hash in parallel for larger (>192 KiB) partial-hash collisions.
        let full_total = full_candidates.len();
        on_progress(DuplicateProgress {
            stage: ScanStage::FullHash,
            completed: 0,
            total: full_total,
        });

        let full_workers = io_workers.min(full_total.max(1));
        if full_workers <= 1 || full_total < 4 {
            let mut full_buf = vec![0u8; FULL_HASH_BUFFER];
            for (idx, path) in full_candidates.into_iter().enumerate() {
                if is_cancelled() {
                    report.cancelled = true;
                    return report;
                }
                match full_hash(&path, &mut full_buf, &is_cancelled) {
                    Ok(Some((size, digest))) => {
                        if size > 0 {
                            by_full.entry((size, digest)).or_default().push(path);
                        }
                    }
                    Ok(None) => {
                        report.cancelled = true;
                        return report;
                    }
                    Err(err) => {
                        report.warnings.push(format!("{}: {err}", path.display()));
                    }
                }
                on_progress(DuplicateProgress {
                    stage: ScanStage::FullHash,
                    completed: idx + 1,
                    total: full_total,
                });
            }
        } else {
            let next_idx = AtomicUsize::new(0);
            let done_count = AtomicUsize::new(0);
            let cancelled_flag = AtomicBool::new(false);
            type FullHashResult = (PathBuf, io::Result<Option<(u64, [u8; 32])>>);
            let results_mutex: Mutex<Vec<FullHashResult>> =
                Mutex::new(Vec::with_capacity(full_total));
            let progress_mutex = Mutex::new(&mut on_progress);
            let cancel_ref = &is_cancelled;
            std::thread::scope(|scope| {
                for _ in 0..full_workers {
                    scope.spawn(|| {
                        let mut buf = vec![0u8; FULL_HASH_BUFFER];
                        let check_cancel =
                            || cancelled_flag.load(Ordering::Relaxed) || cancel_ref();
                        loop {
                            if check_cancel() {
                                cancelled_flag.store(true, Ordering::Relaxed);
                                break;
                            }
                            let i = next_idx.fetch_add(1, Ordering::Relaxed);
                            if i >= full_candidates.len() {
                                break;
                            }
                            let path = &full_candidates[i];
                            let res = full_hash(path, &mut buf, &check_cancel);
                            results_mutex.lock().unwrap().push((path.clone(), res));
                            let mut cb = progress_mutex.lock().unwrap();
                            let done = done_count.fetch_add(1, Ordering::Relaxed) + 1;
                            cb(DuplicateProgress {
                                stage: ScanStage::FullHash,
                                completed: done,
                                total: full_total,
                            });
                        }
                    });
                }
            });
            if cancelled_flag.load(Ordering::Relaxed) || is_cancelled() {
                report.cancelled = true;
                return report;
            }
            for (path, res) in results_mutex.into_inner().unwrap() {
                match res {
                    Ok(Some((size, digest))) => {
                        if size > 0 {
                            by_full.entry((size, digest)).or_default().push(path);
                        }
                    }
                    Ok(None) => {
                        report.cancelled = true;
                        return report;
                    }
                    Err(err) => {
                        report.warnings.push(format!("{}: {err}", path.display()));
                    }
                }
            }
        }
    }

    let mut groups: Vec<DuplicateGroup> = by_full
        .into_iter()
        .filter(|(_, bucket)| bucket.len() >= 2)
        .map(|((size, digest), mut group_paths)| {
            sort_group_paths(&mut group_paths);
            let file_sizes: HashMap<PathBuf, u64> =
                group_paths.iter().map(|p| (p.clone(), size)).collect();
            DuplicateGroup {
                id: 0,
                hash_hex: hex_encode(&digest),
                exact: true,
                min_similarity_pct: 100,
                size,
                file_sizes,
                paths: group_paths,
            }
        })
        .collect();

    groups.sort_by(|a, b| {
        b.reclaimable_bytes()
            .cmp(&a.reclaimable_bytes())
            .then_with(|| a.paths.first().cmp(&b.paths.first()))
    });

    for (idx, group) in groups.iter_mut().enumerate() {
        group.id = idx + 1;
        for path in &group.paths {
            let mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
            report
                .path_snapshots
                .insert(path.clone(), (group.size, mtime));
        }
    }

    report.groups = groups;
    report
}

// ---------------------------------------------------------------------------
// Similar mode: Exact pre-pass + parallel pHash + instant live regrouping
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct IndexedMedia {
    pub path: PathBuf,
    pub format: String,
    pub video: bool,
    pub size: u64,
    pub mtime: Option<SystemTime>,
    pub dimensions: Option<(u32, u32)>,
    pub exact_group_id: Option<usize>,
    /// True if this item produced a usable visual signature (not failed decode / low-entropy).
    pub has_signature: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct SimilarEdge {
    pub a: usize,
    pub b: usize,
    /// Display/mean visual Hamming distance (`0..=MAX_SIMILAR_DISTANCE`).
    pub distance: u8,
    /// Tightest integer Hamming threshold at which this edge qualifies (equals `distance`
    /// for photos; for videos incorporates the per-frame divergence check).
    pub min_threshold: u8,
    pub exact: bool,
    pub same_aspect: bool,
}

/// In-memory index of hashed media and precomputed candidate edges (`distance <= 16`)
/// enabling millisecond live slider regrouping and Undo restoration.
#[derive(Clone, Debug)]
pub struct SimilarScanIndex {
    pub items: Vec<IndexedMedia>,
    /// Exact byte-identical buckets stored in O(N) instead of O(N^2) edges.
    pub exact_buckets: Vec<Vec<usize>>,
    /// Paths trashed by the user (restorable via Undo).
    pub removed: HashSet<PathBuf>,
    /// Paths whose on-disk size/mtime changed externally (never resurrected by regroup or Undo).
    pub stale: HashSet<PathBuf>,
    pub candidate_edges: Vec<SimilarEdge>,
    pub scanned_files: usize,
    pub warnings: Vec<String>,
    pub includes_videos: bool,
}

impl SimilarScanIndex {
    pub fn mark_removed(&mut self, paths: &HashSet<PathBuf>) {
        for p in paths {
            self.removed.insert(p.clone());
        }
    }

    pub fn restore_paths(&mut self, paths: &[PathBuf]) -> bool {
        let mut any = false;
        for p in paths {
            if !self.stale.contains(p) && self.removed.remove(p) {
                any = true;
            }
        }
        any
    }

    /// Single-pass batch rename so chained/swapped moves (`A -> B`, `B -> C`) never collide.
    pub fn rename_paths(&mut self, moves: &HashMap<PathBuf, PathBuf>) {
        if moves.is_empty() {
            return;
        }
        let moved_removed: Vec<_> = moves
            .iter()
            .filter(|(src, _)| self.removed.remove(*src))
            .map(|(_, dst)| dst.clone())
            .collect();
        for dst in moved_removed {
            self.removed.insert(dst);
        }
        let moved_stale: Vec<_> = moves
            .iter()
            .filter(|(src, _)| self.stale.remove(*src))
            .map(|(_, dst)| dst.clone())
            .collect();
        for dst in moved_stale {
            self.stale.insert(dst);
        }
        for item in &mut self.items {
            if let Some(target) = moves.get(item.path.as_path()) {
                item.path = target.clone();
            }
        }
    }

    /// Marks any indexed file that disappeared or changed size/mtime on disk as stale so
    /// subsequent live slider moves or Undo restores can never resurrect outdated matches.
    pub fn invalidate_stale(&mut self, valid_existing: &HashSet<&Path>) -> bool {
        let mut changed = false;
        for item in &self.items {
            if self.removed.contains(&item.path) || self.stale.contains(&item.path) {
                continue;
            }
            if !valid_existing.contains(item.path.as_path())
                || !DuplicateReport::path_matches_expected_snapshot(
                    &item.path, item.size, item.mtime,
                )
            {
                self.stale.insert(item.path.clone());
                changed = true;
            }
        }
        changed
    }

    /// Returns true if the index has no stale items and every active indexed file still
    /// matches its on-disk `(size, mtime)` snapshot and covers the exact requested `scope_paths`.
    pub fn matches_fresh_scope(&self, scope_paths: &HashSet<&Path>) -> bool {
        if !self.stale.is_empty() {
            return false;
        }
        let mut active_count = 0usize;
        for item in &self.items {
            if self.removed.contains(&item.path) {
                continue;
            }
            if !scope_paths.contains(item.path.as_path()) {
                return false;
            }
            if !DuplicateReport::path_matches_expected_snapshot(&item.path, item.size, item.mtime) {
                return false;
            }
            active_count += 1;
        }
        active_count == scope_paths.len()
    }

    /// Build a `DuplicateReport` for the requested `options` using complete-linkage
    /// clustering over exact buckets and precomputed candidate edges.
    pub fn regroup(
        &self,
        options: SimilarOptions,
        current_entries: &[ImageEntry],
        edits: &HashMap<PathBuf, catalog::Edit>,
        pairs: &HashMap<PathBuf, PathBuf>,
    ) -> DuplicateReport {
        let entry_map: HashMap<PathBuf, &ImageEntry> = current_entries
            .iter()
            .map(|e| (e.path.clone(), e))
            .collect();

        // Determine active indices (not trashed, not externally modified, and still in catalog).
        let active: Vec<bool> = self
            .items
            .iter()
            .map(|item| {
                !self.removed.contains(&item.path)
                    && !self.stale.contains(&item.path)
                    && entry_map.contains_key(&item.path)
            })
            .collect();

        // Build same-folder RAW sibling map for active photos (RAW + JPEG/HEIC/HIF only).
        // Skip remapping any photo that belongs to an exact byte-identical bucket (so exact
        // clusters stay unified with their visual matches) or whose RAW partner failed decode.
        let sibling_raw_idx = if options.ignore_raw_pairs {
            build_raw_sibling_index_map(&self.items, &active)
        } else {
            HashMap::new()
        };

        // Map every item in an exact bucket (including inactive old representatives) to the
        // bucket's first currently active member so visual edges computed on `bucket[0]`
        // keep working even if `bucket[0]` itself was trashed.
        let mut active_rep_of: Vec<Option<usize>> = active
            .iter()
            .enumerate()
            .map(|(i, &is_act)| if is_act { Some(i) } else { None })
            .collect();
        for bucket in &self.exact_buckets {
            let first_active = bucket.iter().copied().find(|&i| active[i]);
            for &idx in bucket {
                active_rep_of[idx] = first_active;
            }
        }

        // Resolve effective visual edges after applying threshold, aspect ratio, video, and RAW-pair rules.
        let mut edge_map: HashMap<(usize, usize), (u8, bool)> = HashMap::new();
        for edge in &self.candidate_edges {
            let (Some(ea), Some(eb)) = (active_rep_of[edge.a], active_rep_of[edge.b]) else {
                continue;
            };
            if ea == eb {
                continue;
            }
            if !edge.exact {
                if u32::from(edge.min_threshold) > options.max_distance {
                    continue;
                }
                if !options.include_videos && (self.items[ea].video || self.items[eb].video) {
                    continue;
                }
            }

            let (u, v, remapped) = if !edge.exact && options.ignore_raw_pairs {
                let ra = sibling_raw_idx.get(&ea).copied().unwrap_or(ea);
                let rb = sibling_raw_idx.get(&eb).copied().unwrap_or(eb);
                if ra == rb {
                    continue;
                }
                let did_remap = ra != ea || rb != eb;
                if ra < rb {
                    (ra, rb, did_remap)
                } else {
                    (rb, ra, did_remap)
                }
            } else if ea < eb {
                (ea, eb, false)
            } else {
                (eb, ea, false)
            };

            if !edge.exact && options.ignore_different_aspect_ratios {
                let aspect_ok = if remapped {
                    aspect_ratios_compatible(self.items[u].dimensions, self.items[v].dimensions)
                } else {
                    edge.same_aspect
                };
                if !aspect_ok {
                    continue;
                }
            }

            edge_map
                .entry((u, v))
                .and_modify(|existing| {
                    if (edge.exact && !existing.1)
                        || (edge.exact == existing.1 && edge.distance < existing.0)
                    {
                        *existing = (edge.distance, edge.exact);
                    }
                })
                .or_insert((edge.distance, edge.exact));
        }

        let pair_connection = |a: usize, b: usize| -> Option<(u8, bool)> {
            if a == b {
                return Some((0, true));
            }
            if self.items[a].exact_group_id.is_some()
                && self.items[a].exact_group_id == self.items[b].exact_group_id
            {
                return Some((0, true));
            }
            let key = if a < b { (a, b) } else { (b, a) };
            if let Some(found) = edge_map.get(&key).copied() {
                return Some(found);
            }
            let (Some(ra), Some(rb)) = (active_rep_of[a], active_rep_of[b]) else {
                return None;
            };
            if ra != a || rb != b {
                let rep_key = if ra < rb { (ra, rb) } else { (rb, ra) };
                return edge_map.get(&rep_key).copied();
            }
            None
        };

        let mut sorted_edges: Vec<(usize, usize, u8, bool)> = edge_map
            .iter()
            .map(|(&(u, v), &(dist, exact))| (u, v, dist, exact))
            .collect();
        sorted_edges.sort_by(|a, b| {
            b.3.cmp(&a.3)
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| self.items[a.0].path.cmp(&self.items[b.0].path))
                .then_with(|| self.items[a.1].path.cmp(&self.items[b.1].path))
        });

        // Pre-seed clusters from exact byte-identical buckets in O(N) without O(N^2) edges.
        let mut group_of: Vec<Option<usize>> = vec![None; self.items.len()];
        let mut clusters: Vec<Vec<usize>> = Vec::new();
        for bucket in &self.exact_buckets {
            let active_members: Vec<usize> =
                bucket.iter().copied().filter(|&i| active[i]).collect();
            if active_members.len() >= 2 {
                let gid = clusters.len();
                for &m in &active_members {
                    group_of[m] = Some(gid);
                }
                clusters.push(active_members);
            }
        }

        // Complete-linkage clustering: every member of a group must have a passing edge
        // (or shared exact bucket) to every other member of that group. Two existing
        // clusters also merge when all cross-pairs connect (e.g. exact copies of A and B).
        for (u, v, _dist, _exact) in sorted_edges {
            match (group_of[u], group_of[v]) {
                (None, None) => {
                    let gid = clusters.len();
                    group_of[u] = Some(gid);
                    group_of[v] = Some(gid);
                    clusters.push(vec![u, v]);
                }
                (Some(gid), None) => {
                    if clusters[gid]
                        .iter()
                        .all(|&m| pair_connection(m, v).is_some())
                    {
                        group_of[v] = Some(gid);
                        clusters[gid].push(v);
                    }
                }
                (None, Some(gid)) => {
                    if clusters[gid]
                        .iter()
                        .all(|&m| pair_connection(m, u).is_some())
                    {
                        group_of[u] = Some(gid);
                        clusters[gid].push(u);
                    }
                }
                (Some(ga), Some(gb)) if ga != gb => {
                    // Guard against huge cross-checks; realistic photo groups are small, and
                    // exact+visual merges like [A1,A2] + [B1,B2] easily pass.
                    if clusters[ga].len().saturating_mul(clusters[gb].len()) <= 4096
                        && clusters[ga].iter().all(|&m1| {
                            clusters[gb]
                                .iter()
                                .all(|&m2| pair_connection(m1, m2).is_some())
                        })
                    {
                        let (keep, merge) = if ga < gb { (ga, gb) } else { (gb, ga) };
                        let moved = std::mem::take(&mut clusters[merge]);
                        for m in moved {
                            group_of[m] = Some(keep);
                            clusters[keep].push(m);
                        }
                    }
                }
                (Some(_), Some(_)) => {}
            }
        }

        let preset_ctx = PresetContext::empty(edits, &entry_map, pairs);
        let mut report = DuplicateReport {
            mode: DuplicateModeKind::Similar,
            scanned_files: self.scanned_files,
            warnings: self.warnings.clone(),
            ..Default::default()
        };

        let mut groups = Vec::with_capacity(clusters.len());
        for members in clusters {
            if members.len() < 2 {
                continue;
            }
            let first_exact_gid = self.items[members[0]].exact_group_id;
            let all_same_exact_bucket = first_exact_gid.is_some()
                && members
                    .iter()
                    .all(|&idx| self.items[idx].exact_group_id == first_exact_gid);

            let (all_exact, worst_dist) = if all_same_exact_bucket {
                (true, 0u8)
            } else {
                let mut exact_flag = true;
                let mut worst = 0u8;
                for i in 0..members.len() {
                    for j in (i + 1)..members.len() {
                        if let Some((dist, exact)) = pair_connection(members[i], members[j]) {
                            if !exact {
                                exact_flag = false;
                            }
                            worst = worst.max(dist);
                        } else {
                            exact_flag = false;
                        }
                    }
                }
                (exact_flag, worst)
            };

            let mut paths: Vec<PathBuf> = members
                .iter()
                .map(|&idx| self.items[idx].path.clone())
                .collect();
            let mut file_sizes: HashMap<PathBuf, u64> = HashMap::with_capacity(members.len());
            let mut max_size = 0u64;
            for &idx in &members {
                let item = &self.items[idx];
                file_sizes.insert(item.path.clone(), item.size);
                max_size = max_size.max(item.size);
                report
                    .path_snapshots
                    .insert(item.path.clone(), (item.size, item.mtime));
            }
            sort_group_paths(&mut paths);

            let mut group = DuplicateGroup {
                id: 0,
                hash_hex: String::new(),
                exact: all_exact,
                min_similarity_pct: if all_exact {
                    100
                } else {
                    similarity_percent(u32::from(worst_dist))
                },
                size: max_size,
                file_sizes,
                paths,
            };

            // Place the recommended quality keeper first in the group for clear side-by-side review.
            if let Some(keeper) = recommended_quality_keeper(&group, &preset_ctx).cloned()
                && let Some(pos) = group.paths.iter().position(|p| *p == keeper)
                && pos > 0
            {
                let item = group.paths.remove(pos);
                group.paths.insert(0, item);
            }
            groups.push(group);
        }

        groups.sort_by(|a, b| {
            b.reclaimable_bytes()
                .cmp(&a.reclaimable_bytes())
                .then_with(|| b.min_similarity_pct.cmp(&a.min_similarity_pct))
                .then_with(|| a.paths.first().cmp(&b.paths.first()))
        });
        for (idx, group) in groups.iter_mut().enumerate() {
            group.id = idx + 1;
        }
        report.groups = groups;
        report
    }

    /// When a threshold yields 0 groups, probe looser preset distances to provide a helpful hint.
    pub fn looser_match_hint(
        &self,
        current: SimilarOptions,
        current_entries: &[ImageEntry],
        edits: &HashMap<PathBuf, catalog::Edit>,
        pairs: &HashMap<PathBuf, PathBuf>,
    ) -> Option<(u8, usize)> {
        for &dist in &[
            phash::PRESET_STRICT_BALANCED_DISTANCE,
            phash::PRESET_BALANCED_DISTANCE,
            phash::PRESET_LOOSE_DISTANCE,
            MAX_SIMILAR_DISTANCE,
        ] {
            if dist <= current.max_distance {
                continue;
            }
            let probe = SimilarOptions {
                max_distance: dist,
                ..current
            };
            let rep = self.regroup(probe, current_entries, edits, pairs);
            if !rep.groups.is_empty() {
                return Some((similarity_percent(dist), rep.groups.len()));
            }
        }
        None
    }
}

/// Maps each active non-RAW photo that has an unambiguous same-folder, same-stem RAW
/// sibling (e.g. `IMG_001.CR3` + `IMG_001.JPG` / `IMG_001.HIF` / `IMG_001.HEIC`) to the
/// index of that RAW sibling.
fn build_raw_sibling_index_map(items: &[IndexedMedia], active: &[bool]) -> HashMap<usize, usize> {
    let mut by_stem: HashMap<(PathBuf, String), Vec<usize>> = HashMap::new();
    for (idx, item) in items.iter().enumerate() {
        if !active[idx] || item.video {
            continue;
        }
        let parent = item.path.parent().unwrap_or(Path::new("")).to_path_buf();
        let stem = item
            .path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        if !stem.is_empty() {
            by_stem.entry((parent, stem)).or_default().push(idx);
        }
    }
    let mut map = HashMap::new();
    for bucket in by_stem.values() {
        if bucket.len() < 2 {
            continue;
        }
        let raws: Vec<usize> = bucket
            .iter()
            .copied()
            .filter(|&i| is_raw(&items[i].format))
            .collect();
        if raws.len() != 1 {
            continue;
        }
        let raw_idx = raws[0];
        if !items[raw_idx].has_signature {
            continue;
        }
        for &idx in bucket {
            if idx != raw_idx
                && items[idx].exact_group_id.is_none()
                && matches!(
                    items[idx].format.as_str(),
                    "JPEG" | "JPG" | "HEIC" | "HEIF" | "HIF"
                )
            {
                map.insert(idx, raw_idx);
            }
        }
    }
    map
}

struct Semaphore {
    state: Mutex<usize>,
    cvar: Condvar,
}

impl Semaphore {
    fn new(permits: usize) -> Self {
        Self {
            state: Mutex::new(permits),
            cvar: Condvar::new(),
        }
    }

    fn acquire(&self) -> SemaphoreGuard<'_> {
        let mut count = self.state.lock().unwrap();
        while *count == 0 {
            count = self.cvar.wait(count).unwrap();
        }
        *count -= 1;
        SemaphoreGuard { sem: self }
    }
}

struct SemaphoreGuard<'a> {
    sem: &'a Semaphore,
}

impl Drop for SemaphoreGuard<'_> {
    fn drop(&mut self) {
        let mut count = self.sem.state.lock().unwrap();
        *count += 1;
        self.sem.cvar.notify_one();
    }
}

/// Full Similar-mode scan:
/// 1. Exact byte-hash pre-pass (guarantees exact matches including undecodable/video/>512 MiB files
///    and avoids decoding identical copies more than once).
/// 2. Parallel 63-bit DCT pHash for unique photo representatives (reusing thumbnail & disk caches).
/// 3. Optional duration-filtered 4-frame video pHash via FFmpeg.
/// 4. Precompute all candidate edges up to `MAX_SIMILAR_DISTANCE` (16) so live slider drags are instant.
pub fn scan_similar(
    entries: &[ImageEntry],
    options: SimilarOptions,
    edits: &HashMap<PathBuf, catalog::Edit>,
    pairs: &HashMap<PathBuf, PathBuf>,
    cancel_flag: Arc<AtomicBool>,
    mut on_progress: impl FnMut(DuplicateProgress) + Send,
) -> (DuplicateReport, Option<SimilarScanIndex>) {
    let mut empty_report = DuplicateReport {
        mode: DuplicateModeKind::Similar,
        ..Default::default()
    };
    if entries.len() < 2 {
        return (empty_report, None);
    }

    // Deduplicate input entries by path and collect current metadata snapshots.
    let mut seen = HashSet::with_capacity(entries.len());
    let mut unique_entries: Vec<ImageEntry> = Vec::with_capacity(entries.len());
    let mut metas: Vec<fs::Metadata> = Vec::with_capacity(entries.len());
    let mut warnings: Vec<String> = Vec::new();

    for e in entries {
        if cancel_flag.load(Ordering::Relaxed) {
            empty_report.cancelled = true;
            return (empty_report, None);
        }
        if !seen.insert(e.path.clone()) {
            continue;
        }
        match fs::metadata(&e.path) {
            Ok(meta) if meta.is_file() && meta.len() > 0 => {
                unique_entries.push(e.clone());
                metas.push(meta);
            }
            Ok(_) => {}
            Err(err) => warnings.push(format!("{}: {err}", e.path.display())),
        }
    }

    if unique_entries.len() < 2 {
        empty_report.scanned_files = unique_entries.len();
        empty_report.warnings = warnings;
        return (empty_report, None);
    }

    // Stage 1: Exact byte-hash pre-pass on all eligible files.
    let all_paths: Vec<PathBuf> = unique_entries.iter().map(|e| e.path.clone()).collect();
    let cancel_exact = cancel_flag.clone();
    let exact_report = scan_duplicates(
        &all_paths,
        move || cancel_exact.load(Ordering::Relaxed),
        &mut on_progress,
    );
    if exact_report.cancelled {
        empty_report.cancelled = true;
        return (empty_report, None);
    }
    warnings.extend(exact_report.warnings.clone());

    let path_to_idx: HashMap<PathBuf, usize> = unique_entries
        .iter()
        .enumerate()
        .map(|(i, e)| (e.path.clone(), i))
        .collect();

    // Map each file in an exact duplicate bucket to the bucket's representative index.
    let mut exact_rep: Vec<usize> = (0..unique_entries.len()).collect();
    let mut exact_buckets: Vec<Vec<usize>> = Vec::new();
    for group in &exact_report.groups {
        let mut idxs: Vec<usize> = group
            .paths
            .iter()
            .filter_map(|p| path_to_idx.get(p).copied())
            .collect();
        idxs.sort_unstable();
        if idxs.len() >= 2 {
            let rep = idxs[0];
            for &i in &idxs {
                exact_rep[i] = rep;
            }
            exact_buckets.push(idxs);
        }
    }

    // Load persistent signature cache on this background thread and batch-preload all keys in one query.
    let mut disk_cache = PhashCache::load_default();

    let mut signatures: Vec<Option<ComputedSignature>> = vec![None; unique_entries.len()];
    let mut cache_keys: Vec<String> = Vec::with_capacity(unique_entries.len());
    for (i, e) in unique_entries.iter().enumerate() {
        let meta = &metas[i];
        cache_keys.push(PhashCache::key(
            &e.path,
            meta.len(),
            meta.modified().ok(),
            e.orientation,
            e.video,
        ));
    }
    disk_cache.preload(&cache_keys);
    for (i, key) in cache_keys.iter().enumerate() {
        if let Some(cached) = disk_cache.get(key) {
            signatures[i] = Some(cached);
        }
    }

    // Propagate cached signatures across exact-duplicate buckets so we don't re-decode copies.
    for bucket in &exact_buckets {
        if let Some(found) = bucket.iter().find_map(|&i| signatures[i]) {
            for &i in bucket {
                signatures[i] = Some(found);
            }
        }
    }

    // Stage 2: Parallel photo pHash for uncached photo representatives.
    let photo_work: Vec<usize> = (0..unique_entries.len())
        .filter(|&i| !unique_entries[i].video && exact_rep[i] == i && signatures[i].is_none())
        .collect();

    if !photo_work.is_empty() {
        let total = photo_work.len();
        on_progress(DuplicateProgress {
            stage: ScanStage::HashingPhotos,
            completed: 0,
            total,
        });

        // Bridge `AtomicBool` into `decoder::Cancellation` (`AtomicU64`) so in-flight RAW/HEIC
        // decodes abort cooperatively on cancel.
        let decode_gen = Arc::new(AtomicU64::new(0));
        let stop_bridge = Arc::new(AtomicBool::new(false));
        let bridge_handle = {
            let flag = cancel_flag.clone();
            let gen_ref = decode_gen.clone();
            let stop = stop_bridge.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if flag.load(Ordering::Relaxed) {
                        gen_ref.store(1, Ordering::Relaxed);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            })
        };

        let next_job = AtomicUsize::new(0);
        let done_count = AtomicUsize::new(0);
        let raw_sem = Semaphore::new(MAX_CONCURRENT_RAW_DECODES);
        let results_mutex: Mutex<Vec<(usize, Result<ComputedSignature, String>)>> =
            Mutex::new(Vec::with_capacity(total));
        let progress_mutex = Mutex::new(&mut on_progress);

        let worker_count = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .saturating_sub(1)
            .clamp(2, 8)
            .min(total);

        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    let cancel = crate::media::decoder::Cancellation {
                        generation: decode_gen.clone(),
                        id: 0,
                    };
                    loop {
                        if cancel_flag.load(Ordering::Relaxed) {
                            break;
                        }
                        let pos = next_job.fetch_add(1, Ordering::Relaxed);
                        if pos >= photo_work.len() {
                            break;
                        }
                        let idx = photo_work[pos];
                        let entry = &unique_entries[idx];
                        let meta = &metas[idx];
                        let _permit = if is_raw(&entry.format) {
                            Some(raw_sem.acquire())
                        } else {
                            None
                        };
                        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            hash_photo(entry, meta, &cancel)
                        }))
                        .unwrap_or_else(|_| Err("Photo decoder panicked".into()));
                        drop(_permit);
                        results_mutex.lock().unwrap().push((idx, res));
                        let done = done_count.fetch_add(1, Ordering::Relaxed) + 1;
                        if let Ok(mut cb) = progress_mutex.try_lock() {
                            cb(DuplicateProgress {
                                stage: ScanStage::HashingPhotos,
                                completed: done,
                                total,
                            });
                        }
                    }
                });
            }
        });

        stop_bridge.store(true, Ordering::Relaxed);
        let _ = bridge_handle.join();

        if cancel_flag.load(Ordering::Relaxed) {
            empty_report.cancelled = true;
            return (empty_report, None);
        }

        on_progress(DuplicateProgress {
            stage: ScanStage::HashingPhotos,
            completed: total,
            total,
        });

        for (idx, res) in results_mutex.into_inner().unwrap() {
            match res {
                Ok(sig) => {
                    disk_cache.insert(cache_keys[idx].clone(), sig);
                    signatures[idx] = Some(sig);
                }
                Err(err) if err == "Cancelled" => {
                    empty_report.cancelled = true;
                    return (empty_report, None);
                }
                Err(err) => {
                    warnings.push(format!("{}: {err}", unique_entries[idx].path.display()));
                }
            }
        }
    }

    // Stage 3 (optional): Duration-filtered multi-frame video pHash.
    if options.include_videos && phash::is_ffmpeg_available() {
        let video_indices: Vec<usize> = (0..unique_entries.len())
            .filter(|&i| unique_entries[i].video && exact_rep[i] == i)
            .collect();
        let mut video_durations: Vec<(usize, f64)> = Vec::new();
        if !video_indices.is_empty() {
            let probe_total = video_indices.len();
            on_progress(DuplicateProgress {
                stage: ScanStage::HashingVideos,
                completed: 0,
                total: probe_total,
            });
            for (pos, &i) in video_indices.iter().enumerate() {
                if cancel_flag.load(Ordering::Relaxed) {
                    empty_report.cancelled = true;
                    return (empty_report, None);
                }
                let e = &unique_entries[i];
                if let Some(ComputedSignature {
                    signature: MediaSignature::Video(vs),
                    ..
                }) = signatures[i]
                {
                    video_durations.push((i, vs.duration_secs));
                } else if let Some(dur) = resolve_video_duration(e) {
                    video_durations.push((i, dur));
                }
                on_progress(DuplicateProgress {
                    stage: ScanStage::HashingVideos,
                    completed: pos + 1,
                    total: probe_total,
                });
            }
        }

        let dur_map: HashMap<usize, f64> = video_durations.iter().copied().collect();
        let candidate_vids = duration_candidate_indices(&video_durations);
        let video_work: Vec<usize> = candidate_vids
            .into_iter()
            .filter(|&i| signatures[i].is_none())
            .collect();

        if !video_work.is_empty() {
            let total = video_work.len();
            on_progress(DuplicateProgress {
                stage: ScanStage::HashingVideos,
                completed: 0,
                total,
            });

            let next_job = AtomicUsize::new(0);
            let done_count = AtomicUsize::new(0);
            let results_mutex: Mutex<Vec<(usize, Result<ComputedSignature, String>)>> =
                Mutex::new(Vec::with_capacity(total));
            let progress_mutex = Mutex::new(&mut on_progress);

            let worker_count = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(2)
                .clamp(1, 3)
                .min(total);

            std::thread::scope(|scope| {
                for _ in 0..worker_count {
                    scope.spawn(|| {
                        loop {
                            if cancel_flag.load(Ordering::Relaxed) {
                                break;
                            }
                            let pos = next_job.fetch_add(1, Ordering::Relaxed);
                            if pos >= video_work.len() {
                                break;
                            }
                            let idx = video_work[pos];
                            let res =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    hash_video(
                                        &unique_entries[idx],
                                        dur_map.get(&idx).copied(),
                                        &cancel_flag,
                                    )
                                }))
                                .unwrap_or_else(|_| Err("Video frame extractor panicked".into()));
                            results_mutex.lock().unwrap().push((idx, res));
                            let done = done_count.fetch_add(1, Ordering::Relaxed) + 1;
                            if let Ok(mut cb) = progress_mutex.try_lock() {
                                cb(DuplicateProgress {
                                    stage: ScanStage::HashingVideos,
                                    completed: done,
                                    total,
                                });
                            }
                        }
                    });
                }
            });

            if cancel_flag.load(Ordering::Relaxed) {
                empty_report.cancelled = true;
                return (empty_report, None);
            }

            on_progress(DuplicateProgress {
                stage: ScanStage::HashingVideos,
                completed: total,
                total,
            });

            for (idx, res) in results_mutex.into_inner().unwrap() {
                match res {
                    Ok(sig) => {
                        disk_cache.insert(cache_keys[idx].clone(), sig);
                        signatures[idx] = Some(sig);
                    }
                    Err(err) if err == "Cancelled" => {
                        empty_report.cancelled = true;
                        return (empty_report, None);
                    }
                    Err(err) => {
                        warnings.push(format!("{}: {err}", unique_entries[idx].path.display()));
                    }
                }
            }
        }
    }

    // Save newly computed signatures to disk cache.
    disk_cache.save_if_dirty();

    // Propagate computed representative signatures to all members of each exact bucket.
    for bucket in &exact_buckets {
        let rep = bucket[0];
        if let Some(sig) = signatures[rep] {
            for &i in &bucket[1..] {
                signatures[i] = Some(sig);
            }
        }
    }

    // Stage 4: Precompute candidate edges (`distance <= MAX_SIMILAR_DISTANCE`).
    on_progress(DuplicateProgress {
        stage: ScanStage::Grouping,
        completed: 0,
        total: unique_entries.len(),
    });

    let mut exact_group_of: Vec<Option<usize>> = vec![None; unique_entries.len()];
    for (gid, bucket) in exact_buckets.iter().enumerate() {
        for &idx in bucket {
            exact_group_of[idx] = Some(gid);
        }
    }

    let items: Vec<IndexedMedia> = unique_entries
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let meta = &metas[i];
            let dims = display_dimensions_with_video_rotation(e)
                .or_else(|| signatures[i].and_then(|s| s.dimensions));
            let has_signature = match signatures[i].map(|s| s.signature) {
                Some(MediaSignature::Photo(ps)) => !ps.low_entropy,
                Some(MediaSignature::Video(_)) => true,
                None => false,
            };
            IndexedMedia {
                path: e.path.clone(),
                format: e.format.clone(),
                video: e.video,
                size: meta.len(),
                mtime: meta.modified().ok(),
                dimensions: dims,
                exact_group_id: exact_group_of[i],
                has_signature,
            }
        })
        .collect();

    // Exact byte-identical clusters are stored directly in `exact_buckets` (O(N) memory).
    // Compare only exact-bucket representatives (`exact_rep[i] == i`) so even a 1,000-file
    // exact bucket counts as 1 representative and can never crowd out visual matches against
    // differently encoded copies in the 64-neighbor window.
    let mut photo_by_hash: HashMap<u64, Vec<usize>> = HashMap::new();
    for (i, sig_opt) in signatures.iter().enumerate() {
        if exact_rep[i] != i {
            continue;
        }
        if let Some(ComputedSignature {
            signature: MediaSignature::Photo(ps),
            ..
        }) = sig_opt
            && !ps.low_entropy
        {
            photo_by_hash.entry(ps.hash).or_default().push(i);
        }
    }

    let photo_buckets: Vec<(u64, Vec<usize>)> = photo_by_hash.into_iter().collect();
    // Each neighbor entry is `(min_threshold, distance, neighbor_idx)`.
    let mut per_node_neighbors: Vec<Vec<(u8, u8, usize)>> = vec![Vec::new(); items.len()];

    // 4a. Same-hash visual matches (distance 0) across distinct exact buckets.
    for (_hash, bucket) in &photo_buckets {
        if cancel_flag.load(Ordering::Relaxed) {
            empty_report.cancelled = true;
            return (empty_report, None);
        }
        for i in 0..bucket.len() {
            for j in (i + 1)..bucket.len().min(i + 1 + MAX_EDGES_PER_NODE) {
                let (a, b) = (bucket[i], bucket[j]);
                if exact_group_of[a].is_some() && exact_group_of[a] == exact_group_of[b] {
                    continue;
                }
                push_bounded_neighbor(&mut per_node_neighbors[a], 0, 0, b);
                push_bounded_neighbor(&mut per_node_neighbors[b], 0, 0, a);
            }
        }
    }

    // 4b. Distinct-hash visual comparisons (`1 <= dist <= MAX_SIMILAR_DISTANCE`)
    // over a contiguous `Vec<u64>` parallelized in bounded row stripes so peak memory
    // stays O(STRIPE * bucket_count) and neighbor tie-breaking is 100% deterministic.
    let bucket_count = photo_buckets.len();
    if bucket_count >= 2 {
        let hashes: Vec<u64> = photo_buckets.iter().map(|(h, _)| *h).collect();
        let cmp_workers = if bucket_count >= 256 {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(2)
                .clamp(2, 8)
        } else {
            1
        };
        const STRIPE_ROWS: usize = 64;
        for stripe_start in (0..bucket_count).step_by(STRIPE_ROWS) {
            if cancel_flag.load(Ordering::Relaxed) {
                empty_report.cancelled = true;
                return (empty_report, None);
            }
            let stripe_end = (stripe_start + STRIPE_ROWS).min(bucket_count);
            let stripe_len = stripe_end - stripe_start;
            let mut row_matches: Vec<Vec<(usize, u8)>> = vec![Vec::new(); stripe_len];
            if cmp_workers <= 1 {
                for (local_i, matches_out) in row_matches.iter_mut().enumerate() {
                    let bi = stripe_start + local_i;
                    let ha = hashes[bi];
                    for (offset, &hb) in hashes[bi + 1..].iter().enumerate() {
                        let dist = (ha ^ hb).count_ones();
                        if dist <= MAX_SIMILAR_DISTANCE {
                            matches_out.push((bi + 1 + offset, dist as u8));
                        }
                    }
                }
            } else {
                let chunk_rows = stripe_len.div_ceil(cmp_workers).max(1);
                std::thread::scope(|scope| {
                    let hashes_ref = &hashes;
                    let cancel_ref = &cancel_flag;
                    for (chunk_idx, slice) in row_matches.chunks_mut(chunk_rows).enumerate() {
                        let base_bi = stripe_start + chunk_idx * chunk_rows;
                        scope.spawn(move || {
                            for (offset_i, matches_out) in slice.iter_mut().enumerate() {
                                if cancel_ref.load(Ordering::Relaxed) {
                                    break;
                                }
                                let bi = base_bi + offset_i;
                                let ha = hashes_ref[bi];
                                for (offset, &hb) in hashes_ref[bi + 1..].iter().enumerate() {
                                    let dist = (ha ^ hb).count_ones();
                                    if dist <= MAX_SIMILAR_DISTANCE {
                                        matches_out.push((bi + 1 + offset, dist as u8));
                                    }
                                }
                            }
                        });
                    }
                });
            }
            if cancel_flag.load(Ordering::Relaxed) {
                empty_report.cancelled = true;
                return (empty_report, None);
            }
            for (local_i, matches) in row_matches.into_iter().enumerate() {
                if cancel_flag.load(Ordering::Relaxed) {
                    empty_report.cancelled = true;
                    return (empty_report, None);
                }
                let bi = stripe_start + local_i;
                let members_a = &photo_buckets[bi].1;
                for (bj, d8) in matches {
                    let members_b = &photo_buckets[bj].1;
                    for &a in members_a {
                        for &b in members_b {
                            if exact_group_of[a].is_some() && exact_group_of[a] == exact_group_of[b]
                            {
                                continue;
                            }
                            push_bounded_neighbor(&mut per_node_neighbors[a], d8, d8, b);
                            push_bounded_neighbor(&mut per_node_neighbors[b], d8, d8, a);
                        }
                    }
                }
            }
        }
    }

    // 4c. Video perceptual comparisons (sorted duration-window sweep across exact representatives).
    if options.include_videos {
        let mut videos: Vec<(usize, phash::VideoSignature)> = signatures
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                if exact_rep[i] != i {
                    return None;
                }
                match s {
                    Some(ComputedSignature {
                        signature: MediaSignature::Video(vs),
                        ..
                    }) => Some((i, *vs)),
                    _ => None,
                }
            })
            .collect();
        videos.sort_by(|a, b| a.1.duration_secs.total_cmp(&b.1.duration_secs));

        for i in 0..videos.len() {
            if cancel_flag.load(Ordering::Relaxed) {
                empty_report.cancelled = true;
                return (empty_report, None);
            }
            let (idx_a, sig_a) = videos[i];
            for &(idx_b, sig_b) in &videos[(i + 1)..] {
                if !phash::duration_compatible(sig_a.duration_secs, sig_b.duration_secs) {
                    let max_tol = (sig_b.duration_secs * 0.05).clamp(1.5, 15.0);
                    if sig_b.duration_secs - sig_a.duration_secs > max_tol {
                        break;
                    }
                    continue;
                }
                if exact_group_of[idx_a].is_some() && exact_group_of[idx_a] == exact_group_of[idx_b]
                {
                    continue;
                }
                if let Some((mean_dist, min_thresh)) =
                    video_pair_match_stats(sig_a, sig_b, MAX_SIMILAR_DISTANCE)
                {
                    let d8 = mean_dist as u8;
                    let t8 = min_thresh as u8;
                    push_bounded_neighbor(&mut per_node_neighbors[idx_a], t8, d8, idx_b);
                    push_bounded_neighbor(&mut per_node_neighbors[idx_b], t8, d8, idx_a);
                }
            }
        }
    }

    let mut candidate_edges: Vec<SimilarEdge> = Vec::new();
    let mut edge_seen: HashSet<(usize, usize)> = HashSet::new();
    for (u, neighbors) in per_node_neighbors.into_iter().enumerate() {
        for (min_threshold, dist, v) in neighbors {
            let (a, b) = if u < v { (u, v) } else { (v, u) };
            if edge_seen.insert((a, b)) {
                let same_aspect =
                    aspect_ratios_compatible(items[a].dimensions, items[b].dimensions);
                candidate_edges.push(SimilarEdge {
                    a,
                    b,
                    distance: dist,
                    min_threshold,
                    exact: false,
                    same_aspect,
                });
            }
        }
    }

    on_progress(DuplicateProgress {
        stage: ScanStage::Grouping,
        completed: unique_entries.len(),
        total: unique_entries.len(),
    });

    let index = SimilarScanIndex {
        items,
        exact_buckets,
        removed: HashSet::new(),
        stale: HashSet::new(),
        candidate_edges,
        scanned_files: unique_entries.len(),
        warnings,
        includes_videos: options.include_videos,
    };

    let report = index.regroup(options, &unique_entries, edits, pairs);
    (report, Some(index))
}

/// Insert a candidate visual neighbor while keeping `neighbors` strictly bounded to at
/// most `MAX_EDGES_PER_NODE` smallest `(min_threshold, distance, idx)` entries.
fn push_bounded_neighbor(
    neighbors: &mut Vec<(u8, u8, usize)>,
    min_threshold: u8,
    distance: u8,
    target: usize,
) {
    let candidate = (min_threshold, distance, target);
    if neighbors.iter().any(|&(_, _, idx)| idx == target) {
        return;
    }
    if neighbors.len() < MAX_EDGES_PER_NODE {
        neighbors.push(candidate);
        return;
    }
    if let Some((worst_pos, &worst)) = neighbors.iter().enumerate().max_by_key(|&(_, &v)| v)
        && candidate < worst
    {
        neighbors[worst_pos] = candidate;
    }
}

/// Returns `(digest, is_full_sha256)`. For files `<= 192 KiB`, computes the ordinary
/// full SHA-256 directly so Stage 3 never re-reads the file.
fn partial_hash(path: &Path, size: u64, buf: &mut [u8]) -> io::Result<([u8; 32], bool)> {
    let mut hasher = Sha256::new();
    let mut file = File::open(path)?;

    if size <= PARTIAL_CHUNK * 3 {
        let mut bytes_read = 0u64;
        loop {
            match file.read(buf) {
                Ok(0) => break,
                Ok(n) => {
                    bytes_read = bytes_read.saturating_add(n as u64);
                    hasher.update(&buf[..n]);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        let is_full = bytes_read == size && bytes_read > 0;
        Ok((hasher.finalize().into(), is_full))
    } else {
        hasher.update(size.to_le_bytes());
        let offsets = [
            0u64,
            (size / 2).saturating_sub(PARTIAL_CHUNK / 2),
            size - PARTIAL_CHUNK,
        ];
        for offset in offsets {
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(buf)?;
            hasher.update(&*buf);
        }
        Ok((hasher.finalize().into(), false))
    }
}

fn full_hash(
    path: &Path,
    buf: &mut [u8],
    is_cancelled: &impl Fn() -> bool,
) -> io::Result<Option<(u64, [u8; 32])>> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut total_read = 0u64;

    loop {
        if is_cancelled() {
            return Ok(None);
        }
        match file.read(buf) {
            Ok(0) => break,
            Ok(n) => {
                total_read = total_read.saturating_add(n as u64);
                hasher.update(&buf[..n]);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }

    Ok(Some((total_read, hasher.finalize().into())))
}

fn hex_encode(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn sort_group_paths(paths: &mut [PathBuf]) {
    let snapshot: Vec<PathBuf> = paths.to_vec();
    paths.sort_by(|a, b| {
        let a_copy = is_copy_named_in_group(a, &snapshot);
        let b_copy = is_copy_named_in_group(b, &snapshot);
        a_copy
            .cmp(&b_copy)
            .then_with(|| filename_len(a).cmp(&filename_len(b)))
            .then_with(|| path_depth(a).cmp(&path_depth(b)))
            .then_with(|| a.cmp(b))
    });
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const TB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;

    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let b = bytes as f64;
    if b < MB {
        let v = b / KB;
        if v >= 100.0 {
            format!("{v:.0} KB")
        } else {
            format!("{v:.1} KB")
        }
    } else if b < GB {
        let v = b / MB;
        if v >= 100.0 {
            format!("{v:.0} MB")
        } else {
            format!("{v:.1} MB")
        }
    } else if b < TB {
        let v = b / GB;
        if v >= 100.0 {
            format!("{v:.0} GB")
        } else {
            format!("{v:.1} GB")
        }
    } else {
        format!("{:.1} TB", b / TB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::library::records as catalog;
    use image::{ImageFormat, Rgba, RgbaImage};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tempfile::tempdir;

    fn write_bytes(path: &Path, data: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, data).unwrap();
    }

    fn write_pattern_png(path: &Path, w: u32, h: u32, shift: i16, variant: u8) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut img = RgbaImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let fx = x as f64 / w as f64;
                let fy = y as f64 / h as f64;
                let base = if variant == 0 {
                    if fy < 0.45 + 0.15 * (fx * 4.0).sin() {
                        215.0 - fy * 110.0
                    } else {
                        40.0 + fx * 65.0 + (fy - 0.5) * 35.0
                    }
                } else {
                    let dx = fx - 0.5;
                    let dy = fy - 0.5;
                    if dx * dx + dy * dy < 0.08 {
                        235.0
                    } else {
                        20.0 + 40.0 * (fx * 5.0).cos()
                    }
                };
                let v = (base as i16 + shift).clamp(0, 255) as u8;
                img.put_pixel(x, y, Rgba([v, v, v, 255]));
            }
        }
        img.save_with_format(path, ImageFormat::Png).unwrap();
    }

    fn make_entry(path: PathBuf, format: &str, w: u32, h: u32, camera: bool) -> ImageEntry {
        let mut metadata = serde_json::json!({
            "ImageWidth": w,
            "ImageHeight": h,
        });
        if camera {
            metadata["Make"] = serde_json::json!("Fujifilm");
            metadata["Model"] = serde_json::json!("X-T5");
        }
        ImageEntry {
            path,
            format: format.into(),
            orientation: 1,
            video: false,
            date: if camera {
                Some(chrono::Utc::now())
            } else {
                None
            },
            metadata: Arc::new(metadata),
            source: if camera {
                "EXIF capture date"
            } else {
                "File modified date"
            },
            file_size: None,
            mtime_ns: None,
        }
    }

    #[test]
    fn unique_sizes_skip_hashing_and_find_no_groups() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.jpg");
        let b = dir.path().join("b.jpg");
        let empty = dir.path().join("empty.jpg");
        write_bytes(&a, b"alpha");
        write_bytes(&b, b"bravo-longer");
        write_bytes(&empty, b"");

        let mut stages = Vec::new();
        let report = scan_duplicates(&[a, b, empty], || false, |p| stages.push(p.stage));

        assert!(!report.cancelled);
        assert_eq!(report.scanned_files, 2);
        assert!(report.groups.is_empty());
        assert!(stages.iter().all(|s| *s == ScanStage::Sizes));
    }

    #[test]
    fn large_files_with_same_start_and_end_but_different_middle_are_not_grouped() {
        let dir = tempdir().unwrap();
        let size = 256 * 1024;
        let data_a = vec![0x42u8; size];
        let mut data_b = vec![0x42u8; size];
        let mut data_c = vec![0x42u8; size];

        data_b[size / 2] = 0x99;
        data_c[80 * 1024] = 0x77;

        let pa = dir.path().join("a.bin");
        let pb = dir.path().join("b.bin");
        let pc = dir.path().join("c.bin");
        let pd = dir.path().join("d.bin");
        write_bytes(&pa, &data_a);
        write_bytes(&pb, &data_b);
        write_bytes(&pc, &data_c);
        write_bytes(&pd, &data_a);

        let report = scan_duplicates(&[pa.clone(), pb, pc, pd.clone()], || false, |_| {});

        assert!(!report.cancelled);
        assert_eq!(report.scanned_files, 4);
        assert_eq!(report.groups.len(), 1);
        assert_eq!(report.groups[0].size, size as u64);
        assert_eq!(report.groups[0].paths, vec![pa, pd]);
    }

    #[test]
    fn exact_duplicates_grouped_and_sorted_by_reclaimable_bytes() {
        let dir = tempdir().unwrap();
        let big_payload = vec![0xABu8; 2000];
        let g1_orig = dir.path().join("photo.jpg");
        let g1_copy1 = dir.path().join("photo (1).jpg");
        let g1_copy2 = dir.path().join("sub/photo copy.jpg");
        write_bytes(&g1_orig, &big_payload);
        write_bytes(&g1_copy1, &big_payload);
        write_bytes(&g1_copy2, &big_payload);

        let small_payload = vec![0xCDu8; 500];
        let g2_a = dir.path().join("deep/nested/small.jpg");
        let g2_b = dir.path().join("small.jpg");
        write_bytes(&g2_a, &small_payload);
        write_bytes(&g2_b, &small_payload);

        let unique = dir.path().join("unique.jpg");
        write_bytes(&unique, b"just me");

        let report = scan_duplicates(
            &[
                g1_copy2.clone(),
                g1_copy1.clone(),
                g1_orig.clone(),
                g2_a.clone(),
                g2_b.clone(),
                unique,
            ],
            || false,
            |_| {},
        );

        assert!(!report.cancelled);
        assert_eq!(report.scanned_files, 6);
        assert_eq!(report.groups.len(), 2);
        assert_eq!(report.total_duplicate_files(), 5);
        assert_eq!(report.total_reclaimable_bytes(), 4500);
        assert_eq!(report.groups[0].id, 1);
        assert_eq!(report.groups[0].paths[0], g1_orig);
        assert_eq!(report.groups[1].id, 2);
        assert_eq!(report.groups[1].paths[0], g2_b);
    }

    #[test]
    fn cancellation_stops_scan_cleanly() {
        let dir = tempdir().unwrap();
        let p1 = dir.path().join("a.jpg");
        let p2 = dir.path().join("b.jpg");
        write_bytes(&p1, b"same-content");
        write_bytes(&p2, b"same-content");

        let cancel = AtomicBool::new(false);
        let report = scan_duplicates(
            &[p1, p2],
            || cancel.load(Ordering::Relaxed),
            |progress| {
                if progress.stage == ScanStage::PartialHash {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
        );

        assert!(report.cancelled);
        assert!(report.groups.is_empty());
    }

    #[test]
    fn rename_path_updates_groups_file_sizes_and_snapshots() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.jpg");
        let b = dir.path().join("b.jpg");
        let b_moved = dir.path().join("sub/b.jpg");
        write_bytes(&a, b"exact-same-photo");
        write_bytes(&b, b"exact-same-photo");

        let mut report = scan_duplicates(&[a.clone(), b.clone()], || false, |_| {});
        fs::create_dir_all(b_moved.parent().unwrap()).unwrap();
        fs::rename(&b, &b_moved).unwrap();
        report.rename_path(&b, &b_moved);

        assert!(
            report
                .find_changed_paths(&[a.clone(), b_moved.clone()])
                .is_empty()
        );
        assert!(report.groups[0].paths.contains(&b_moved));
        assert_eq!(report.groups[0].file_size(&b_moved), 16);
    }

    #[test]
    fn keeper_validation_catches_externally_modified_unselected_keeper() {
        let dir = tempdir().unwrap();
        let keeper = dir.path().join("orig.jpg");
        let copy = dir.path().join("orig (1).jpg");
        write_bytes(&keeper, b"identical-bytes");
        write_bytes(&copy, b"identical-bytes");

        let report = scan_duplicates(&[keeper.clone(), copy.clone()], || false, |_| {});
        // External process removes or modifies the keeper while user only selected `copy`.
        fs::remove_file(&keeper).unwrap();

        let changed = report.find_changed_paths_in_affected_groups(std::slice::from_ref(&copy));
        assert_eq!(changed, vec![keeper]);
    }

    #[test]
    fn smart_exact_selects_all_duplicates_protecting_ratings_and_copy_preference() {
        let dir = tempdir().unwrap();
        let g1_orig = dir.path().join("a/IMG_001.jpg");
        let g1_same_name = dir.path().join("b/IMG_001.jpg");
        let g2_orig = dir.path().join("photo.jpg");
        let g2_copy_rated = dir.path().join("photo (1).jpg");
        let g3_orig = dir.path().join("trip.jpg");
        let g3_copy = dir.path().join("trip (1).jpg");
        for p in [
            &g1_orig,
            &g1_same_name,
            &g2_orig,
            &g2_copy_rated,
            &g3_orig,
            &g3_copy,
        ] {
            write_bytes(p, b"identical");
        }

        let groups = vec![
            DuplicateGroup {
                id: 1,
                hash_hex: "1".into(),
                exact: true,
                min_similarity_pct: 100,
                size: 9,
                file_sizes: HashMap::new(),
                paths: vec![g1_orig.clone(), g1_same_name.clone()],
            },
            DuplicateGroup {
                id: 2,
                hash_hex: "2".into(),
                exact: true,
                min_similarity_pct: 100,
                size: 9,
                file_sizes: HashMap::new(),
                paths: vec![g2_orig.clone(), g2_copy_rated.clone()],
            },
            DuplicateGroup {
                id: 3,
                hash_hex: "3".into(),
                exact: true,
                min_similarity_pct: 100,
                size: 9,
                file_sizes: HashMap::new(),
                paths: vec![g3_orig.clone(), g3_copy.clone()],
            },
        ];

        let mut edits = HashMap::new();
        edits.insert(
            g2_copy_rated.clone(),
            catalog::Edit {
                rating: 5,
                ..Default::default()
            },
        );
        let entries = HashMap::new();
        let pairs = HashMap::new();
        let ctx = PresetContext::empty(&edits, &entries, &pairs);

        let selected = select_by_preset(&groups, DuplicateSelectPreset::SmartExact, &ctx);

        // Group 1 (identical filenames across folders): still selects 1 duplicate!
        assert_eq!(
            [&g1_orig, &g1_same_name]
                .iter()
                .filter(|p| selected.contains(**p))
                .count(),
            1
        );
        // Group 2 (5-star copy vs unrated original): protects the 5-star copy!
        assert!(!selected.contains(&g2_copy_rated));
        assert!(selected.contains(&g2_orig));
        // Group 3 (unrated original vs unrated copy): selects copy-named file!
        assert!(!selected.contains(&g3_orig));
        assert!(selected.contains(&g3_copy));
    }

    #[test]
    fn keep_highest_quality_ranks_resolution_then_raw_exif_size_then_rating_transitively() {
        let dir = tempdir().unwrap();
        let p_raw = dir.path().join("shot.raf");
        let p_big_jpg = dir.path().join("shot.jpg");
        let p_small_jpg = dir.path().join("shot_small.jpg");
        let p_stripped = dir.path().join("whatsapp.jpg");

        let e_raw = make_entry(p_raw.clone(), "RAF", 6024, 4024, true); // within 2% of 6000x4000
        let e_big = make_entry(p_big_jpg.clone(), "JPEG", 6000, 4000, true);
        let e_small = make_entry(p_small_jpg.clone(), "JPEG", 1920, 1280, true);
        let e_strip = make_entry(p_stripped.clone(), "JPEG", 6000, 4000, false);

        let mut entries_map: HashMap<PathBuf, &ImageEntry> = HashMap::new();
        entries_map.insert(p_raw.clone(), &e_raw);
        entries_map.insert(p_big_jpg.clone(), &e_big);
        entries_map.insert(p_small_jpg.clone(), &e_small);
        entries_map.insert(p_stripped.clone(), &e_strip);

        // Even if stripped export has a huge file size and small JPEG is 5-star,
        // RAW beats JPEG at same resolution, and camera EXIF beats stripped export.
        let mut edits = HashMap::new();
        edits.insert(
            p_small_jpg.clone(),
            catalog::Edit {
                rating: 5,
                ..Default::default()
            },
        );
        let pairs = HashMap::new();
        let ctx = PresetContext::empty(&edits, &entries_map, &pairs);

        let group = DuplicateGroup {
            id: 1,
            hash_hex: String::new(),
            exact: false,
            min_similarity_pct: 92,
            size: 30_000_000,
            file_sizes: HashMap::from([
                (p_raw.clone(), 30_000_000),
                (p_big_jpg.clone(), 6_000_000),
                (p_small_jpg.clone(), 500_000),
                (p_stripped.clone(), 9_000_000),
            ]),
            paths: vec![
                p_small_jpg.clone(),
                p_stripped.clone(),
                p_big_jpg.clone(),
                p_raw.clone(),
            ],
        };
        assert_eq!(recommended_quality_keeper(&group, &ctx), Some(&p_raw));

        // Without RAW, camera-EXIF JPEG beats larger stripped re-save of same resolution.
        let group_no_raw = DuplicateGroup {
            paths: vec![p_small_jpg.clone(), p_stripped.clone(), p_big_jpg.clone()],
            ..group.clone()
        };
        assert_eq!(
            recommended_quality_keeper(&group_no_raw, &ctx),
            Some(&p_big_jpg)
        );
    }

    #[test]
    fn similar_scan_groups_resized_copy_suppresses_raw_pair_and_keeps_exact_matches() {
        let dir = tempdir().unwrap();
        let orig = dir.path().join("IMG_100.png");
        let small = dir.path().join("exports/IMG_100_small.png");
        let exact_copy = dir.path().join("backup/IMG_100.png");
        let distinct = dir.path().join("IMG_200.png");

        write_pattern_png(&orig, 240, 160, 0, 0);
        write_pattern_png(&small, 120, 80, 12, 0);
        fs::create_dir_all(exact_copy.parent().unwrap()).unwrap();
        fs::copy(&orig, &exact_copy).unwrap();
        write_pattern_png(&distinct, 240, 160, 0, 1);

        let entries = vec![
            make_entry(orig.clone(), "PNG", 240, 160, true),
            make_entry(small.clone(), "PNG", 120, 80, false),
            make_entry(exact_copy.clone(), "PNG", 240, 160, true),
            make_entry(distinct.clone(), "PNG", 240, 160, true),
        ];

        let opts = SimilarOptions {
            max_distance: 6,
            ignore_raw_pairs: true,
            ignore_different_aspect_ratios: true,
            include_videos: false,
        };
        let (report, index) = scan_similar(
            &entries,
            opts,
            &HashMap::new(),
            &HashMap::new(),
            Arc::new(AtomicBool::new(false)),
            |_| {},
        );
        let index = index.expect("index should be built");
        assert!(!report.cancelled);
        assert_eq!(report.groups.len(), 1);
        assert_eq!(report.groups[0].paths.len(), 3);
        assert!(!report.groups[0].paths.contains(&distinct));

        // Tightening to distance 0 keeps only the byte-identical pair!
        let exact_only = index.regroup(
            SimilarOptions {
                max_distance: 0,
                ..opts
            },
            &entries,
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(exact_only.groups.len(), 1);
        assert!(exact_only.groups[0].exact);
        assert_eq!(exact_only.groups[0].paths.len(), 2);
        assert!(exact_only.groups[0].paths.contains(&orig));
        assert!(exact_only.groups[0].paths.contains(&exact_copy));
    }

    #[test]
    fn complete_linkage_prevents_chaining_and_merges_connected_exact_buckets() {
        let items = vec![
            IndexedMedia {
                path: PathBuf::from("/a.jpg"),
                format: "JPEG".into(),
                video: false,
                size: 1000,
                mtime: None,
                dimensions: Some((1000, 1000)),
                exact_group_id: None,
                has_signature: true,
            },
            IndexedMedia {
                path: PathBuf::from("/b.jpg"),
                format: "JPEG".into(),
                video: false,
                size: 1000,
                mtime: None,
                dimensions: Some((1000, 1000)),
                exact_group_id: None,
                has_signature: true,
            },
            IndexedMedia {
                path: PathBuf::from("/c.jpg"),
                format: "JPEG".into(),
                video: false,
                size: 1000,
                mtime: None,
                dimensions: Some((1000, 1000)),
                exact_group_id: None,
                has_signature: true,
            },
        ];
        // A-B has dist 5, B-C has dist 5, but A-C does NOT pass (no edge).
        let index = SimilarScanIndex {
            items: items.clone(),
            exact_buckets: Vec::new(),
            removed: HashSet::new(),
            stale: HashSet::new(),
            candidate_edges: vec![
                SimilarEdge {
                    a: 0,
                    b: 1,
                    distance: 5,
                    min_threshold: 5,
                    exact: false,
                    same_aspect: true,
                },
                SimilarEdge {
                    a: 1,
                    b: 2,
                    distance: 5,
                    min_threshold: 5,
                    exact: false,
                    same_aspect: true,
                },
            ],
            scanned_files: 3,
            warnings: Vec::new(),
            includes_videos: false,
        };
        let entries: Vec<ImageEntry> = items
            .iter()
            .map(|it| make_entry(it.path.clone(), "JPEG", 1000, 1000, false))
            .collect();
        let report = index.regroup(
            SimilarOptions {
                max_distance: 6,
                ..Default::default()
            },
            &entries,
            &HashMap::new(),
            &HashMap::new(),
        );
        // C must NOT join [A, B] because A-C doesn't meet the threshold.
        assert_eq!(report.groups.len(), 1);
        assert_eq!(report.groups[0].paths.len(), 2);

        // Two exact buckets [A1, A2] and [B1, B2] where all cross-pairs visually match MUST merge into 1 4-file group!
        let merged_items = vec![
            IndexedMedia {
                path: PathBuf::from("/a1.jpg"),
                format: "JPEG".into(),
                video: false,
                size: 2000,
                mtime: None,
                dimensions: Some((2000, 2000)),
                exact_group_id: Some(0),
                has_signature: true,
            },
            IndexedMedia {
                path: PathBuf::from("/a2.jpg"),
                format: "JPEG".into(),
                video: false,
                size: 2000,
                mtime: None,
                dimensions: Some((2000, 2000)),
                exact_group_id: Some(0),
                has_signature: true,
            },
            IndexedMedia {
                path: PathBuf::from("/b1.jpg"),
                format: "JPEG".into(),
                video: false,
                size: 500,
                mtime: None,
                dimensions: Some((1000, 1000)),
                exact_group_id: Some(1),
                has_signature: true,
            },
            IndexedMedia {
                path: PathBuf::from("/b2.jpg"),
                format: "JPEG".into(),
                video: false,
                size: 500,
                mtime: None,
                dimensions: Some((1000, 1000)),
                exact_group_id: Some(1),
                has_signature: true,
            },
        ];
        let mut cross_edges = Vec::new();
        for a in [0usize, 1] {
            for b in [2usize, 3] {
                cross_edges.push(SimilarEdge {
                    a,
                    b,
                    distance: 3,
                    min_threshold: 3,
                    exact: false,
                    same_aspect: true,
                });
            }
        }
        let merged_index = SimilarScanIndex {
            items: merged_items.clone(),
            exact_buckets: vec![vec![0, 1], vec![2, 3]],
            removed: HashSet::new(),
            stale: HashSet::new(),
            candidate_edges: cross_edges,
            scanned_files: 4,
            warnings: Vec::new(),
            includes_videos: false,
        };
        let merged_entries: Vec<ImageEntry> = merged_items
            .iter()
            .map(|it| make_entry(it.path.clone(), "JPEG", 1000, 1000, false))
            .collect();
        let merged_report = merged_index.regroup(
            SimilarOptions {
                max_distance: 6,
                ..Default::default()
            },
            &merged_entries,
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(merged_report.groups.len(), 1);
        assert_eq!(merged_report.groups[0].paths.len(), 4);
    }

    #[test]
    fn raw_sibling_suppression_protects_paired_jpeg_only_not_png_exports() {
        let items = vec![
            IndexedMedia {
                path: PathBuf::from("/shoot/IMG_001.RAF"),
                format: "RAF".into(),
                video: false,
                size: 30_000_000,
                mtime: None,
                dimensions: Some((6000, 4000)),
                exact_group_id: None,
                has_signature: true,
            },
            IndexedMedia {
                path: PathBuf::from("/shoot/IMG_001.JPG"),
                format: "JPEG".into(),
                video: false,
                size: 6_000_000,
                mtime: None,
                dimensions: Some((6000, 4000)),
                exact_group_id: None,
                has_signature: true,
            },
            IndexedMedia {
                path: PathBuf::from("/exports/IMG_001_web.JPG"),
                format: "JPEG".into(),
                video: false,
                size: 400_000,
                mtime: None,
                dimensions: Some((1200, 800)),
                exact_group_id: None,
                has_signature: true,
            },
            IndexedMedia {
                path: PathBuf::from("/shoot/IMG_001.png"),
                format: "PNG".into(),
                video: false,
                size: 12_000_000,
                mtime: None,
                dimensions: Some((6000, 4000)),
                exact_group_id: None,
                has_signature: true,
            },
        ];
        // Pair matches each other AND JPEG matches the web export.
        let index = SimilarScanIndex {
            items: items.clone(),
            exact_buckets: Vec::new(),
            removed: HashSet::new(),
            stale: HashSet::new(),
            candidate_edges: vec![
                SimilarEdge {
                    a: 0,
                    b: 1,
                    distance: 2,
                    min_threshold: 2,
                    exact: false,
                    same_aspect: true,
                },
                SimilarEdge {
                    a: 1,
                    b: 2,
                    distance: 3,
                    min_threshold: 3,
                    exact: false,
                    same_aspect: true,
                },
            ],
            scanned_files: 4,
            warnings: Vec::new(),
            includes_videos: false,
        };
        let entries: Vec<ImageEntry> = items
            .iter()
            .map(|it| make_entry(it.path.clone(), &it.format, 6000, 4000, true))
            .collect();

        // PNG sharing the same stem is NOT mapped onto the RAW sibling.
        let sibling_map = build_raw_sibling_index_map(&items, &[true, true, true, true]);
        assert_eq!(sibling_map.get(&1), Some(&0));
        assert_eq!(sibling_map.get(&3), None);

        let report = index.regroup(
            SimilarOptions {
                max_distance: 6,
                ignore_raw_pairs: true,
                ..Default::default()
            },
            &entries,
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(report.groups.len(), 1);
        assert_eq!(report.groups[0].paths.len(), 2);
        assert!(
            report.groups[0]
                .paths
                .contains(&PathBuf::from("/shoot/IMG_001.RAF"))
        );
        assert!(
            report.groups[0]
                .paths
                .contains(&PathBuf::from("/exports/IMG_001_web.JPG"))
        );
        assert!(
            !report.groups[0]
                .paths
                .contains(&PathBuf::from("/shoot/IMG_001.JPG"))
        );
    }

    #[test]
    fn video_min_threshold_enforces_per_frame_agreement_on_live_tightening() {
        // Mean distance is 6, but 2 slots have distance 11 -> at max_distance 6, per-frame limit is 10
        // so only 2/4 slots pass (< 3/4), requiring min_threshold = 7!
        let slot = |h: u64| phash::VideoFrameSlot {
            valid: true,
            low_entropy: false,
            hash: h,
        };
        let a = phash::VideoSignature {
            duration_secs: 20.0,
            slots: [slot(0), slot(0), slot(0), slot(0)],
        };
        let b = phash::VideoSignature {
            duration_secs: 20.0,
            slots: [
                slot(0),
                slot(0),
                slot((1u64 << 11) - 1),
                slot((1u64 << 11) - 1),
            ],
        };
        let stats = video_pair_match_stats(a, b, MAX_SIMILAR_DISTANCE).unwrap();
        assert_eq!(stats.0, 6); // mean distance = 6
        assert_eq!(stats.1, 7); // min_threshold = 7 (11 - 4)
        assert_eq!(phash::video_pair_distance(a, b, 6), None);
        assert_eq!(phash::video_pair_distance(a, b, 7), Some(6));
    }

    #[test]
    fn copy_suffix_and_all_in_group_trash_guard_work() {
        assert_eq!(parse_copy_suffix("photo (1)"), Some(("photo".into(), 1)));
        assert_eq!(
            parse_copy_suffix("photo - Copy (2)"),
            Some(("photo".into(), 2))
        );
        assert_eq!(parse_copy_suffix("photocopy"), None);
        // Sequential camera burst numbers (3+ digits or leading zero) must NOT be treated as copies.
        let burst = vec![
            PathBuf::from("/shoot/IMG_1234.jpg"),
            PathBuf::from("/shoot/IMG_1235.jpg"),
            PathBuf::from("/shoot/DSC_0001.jpg"),
            PathBuf::from("/shoot/DSC_0002.jpg"),
        ];
        for p in &burst {
            assert!(!is_copy_named_in_group(p, &burst));
        }

        // Trashing an exact-bucket representative preserves its visual link to a re-encoded copy.
        let mut bucket_items = Vec::new();
        let mut exact_indices = Vec::new();
        for i in 0..3 {
            bucket_items.push(IndexedMedia {
                path: PathBuf::from(format!("/copy_{i}.jpg")),
                format: "JPEG".into(),
                video: false,
                size: 2000,
                mtime: None,
                dimensions: Some((1000, 1000)),
                exact_group_id: Some(0),
                has_signature: true,
            });
            exact_indices.push(i);
        }
        bucket_items.push(IndexedMedia {
            path: PathBuf::from("/reencode.jpg"),
            format: "JPEG".into(),
            video: false,
            size: 500,
            mtime: None,
            dimensions: Some((1000, 1000)),
            exact_group_id: None,
            has_signature: true,
        });
        let mut bucket_index = SimilarScanIndex {
            items: bucket_items.clone(),
            exact_buckets: vec![exact_indices],
            removed: HashSet::from([PathBuf::from("/copy_0.jpg")]),
            stale: HashSet::new(),
            // Visual edge stored only on original exact representative `0`.
            candidate_edges: vec![SimilarEdge {
                a: 0,
                b: 3,
                distance: 1,
                min_threshold: 1,
                exact: false,
                same_aspect: true,
            }],
            scanned_files: 4,
            warnings: Vec::new(),
            includes_videos: false,
        };
        let bucket_entries: Vec<ImageEntry> = bucket_items
            .iter()
            .skip(1)
            .map(|it| make_entry(it.path.clone(), "JPEG", 1000, 1000, false))
            .collect();
        let bucket_report = bucket_index.regroup(
            SimilarOptions::default(),
            &bucket_entries,
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(bucket_report.groups.len(), 1);
        assert_eq!(bucket_report.groups[0].paths.len(), 3);
        assert!(
            bucket_report.groups[0]
                .paths
                .contains(&PathBuf::from("/reencode.jpg"))
        );
        bucket_index.removed.clear();

        let a = PathBuf::from("/a.jpg");
        let b = PathBuf::from("/b.jpg");
        let c = PathBuf::from("/c.jpg");
        let d = PathBuf::from("/d.jpg");
        let report = DuplicateReport {
            mode: DuplicateModeKind::Similar,
            groups: vec![
                DuplicateGroup {
                    id: 1,
                    hash_hex: String::new(),
                    exact: false,
                    min_similarity_pct: 92,
                    size: 100,
                    file_sizes: HashMap::new(),
                    paths: vec![a.clone(), b.clone()],
                },
                DuplicateGroup {
                    id: 2,
                    hash_hex: String::new(),
                    exact: false,
                    min_similarity_pct: 90,
                    size: 100,
                    file_sizes: HashMap::new(),
                    paths: vec![c.clone(), d.clone()],
                },
            ],
            ..Default::default()
        };
        let safe_sel: HashSet<PathBuf> = [b.clone(), d.clone()].into_iter().collect();
        assert_eq!(report.groups_losing_all_files(&safe_sel), (0, 0));

        let unsafe_sel: HashSet<PathBuf> = [a, b, d].into_iter().collect();
        assert_eq!(report.groups_losing_all_files(&unsafe_sel), (1, 2));
    }

    #[test]
    fn format_bytes_formats_compactly() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(4 * 1024 * 1024), "4.0 MB");
    }
}
