//! Three-stage exact duplicate scanner and smart selection presets.

pub mod presets;
pub mod ui;
pub use presets::*;

use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::SystemTime,
};

const PARTIAL_CHUNK: u64 = 64 * 1024;
const FULL_HASH_BUFFER: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanStage {
    Sizes,
    PartialHash,
    FullHash,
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
    #[cfg_attr(not(test), allow(dead_code))]
    pub hash_hex: String,
    pub size: u64,
    pub paths: Vec<PathBuf>,
}

impl DuplicateGroup {
    pub fn reclaimable_bytes(&self) -> u64 {
        self.size
            .saturating_mul(self.paths.len().saturating_sub(1) as u64)
    }
}

#[derive(Clone, Debug, Default)]
pub struct DuplicateReport {
    pub groups: Vec<DuplicateGroup>,
    pub path_snapshots: HashMap<PathBuf, (u64, Option<SystemTime>)>,
    pub scanned_files: usize,
    pub cancelled: bool,
    pub warnings: Vec<String>,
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

    pub fn prune_removed(&mut self, removed: &HashSet<PathBuf>) {
        if removed.is_empty() {
            return;
        }
        for p in removed {
            self.path_snapshots.remove(p);
        }
        for group in &mut self.groups {
            group.paths.retain(|p| !removed.contains(p));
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
    pub fn find_changed_paths(&self, paths: &[PathBuf]) -> Vec<PathBuf> {
        paths
            .iter()
            .filter(|p| !self.path_matches_snapshot(p))
            .cloned()
            .collect()
    }

    fn path_matches_snapshot(&self, path: &Path) -> bool {
        let Some(&(expected_size, expected_mtime)) = self.path_snapshots.get(path) else {
            return false;
        };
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
}

pub fn scan_duplicates(
    paths: &[PathBuf],
    is_cancelled: impl Fn() -> bool,
    mut on_progress: impl FnMut(DuplicateProgress),
) -> DuplicateReport {
    let mut report = DuplicateReport::default();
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

    // Stage 2: Partial hash (first + middle + last 64 KiB)
    let partial_total = partial_candidates.len();
    on_progress(DuplicateProgress {
        stage: ScanStage::PartialHash,
        completed: 0,
        total: partial_total,
    });

    let mut partial_buf = vec![0u8; PARTIAL_CHUNK as usize];
    let mut by_partial: HashMap<(u64, [u8; 32]), Vec<PathBuf>> = HashMap::new();

    for (idx, (size, path)) in partial_candidates.into_iter().enumerate() {
        if is_cancelled() {
            report.cancelled = true;
            return report;
        }
        match partial_hash(&path, size, &mut partial_buf) {
            Ok(digest) => {
                by_partial.entry((size, digest)).or_default().push(path);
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

    let mut full_candidates: Vec<PathBuf> = Vec::new();
    for ((_size, _digest), bucket) in by_partial {
        if bucket.len() >= 2 {
            full_candidates.extend(bucket);
        }
    }

    if full_candidates.is_empty() {
        return report;
    }

    // Stage 3: Full SHA-256 hash
    let full_total = full_candidates.len();
    on_progress(DuplicateProgress {
        stage: ScanStage::FullHash,
        completed: 0,
        total: full_total,
    });

    let mut full_buf = vec![0u8; FULL_HASH_BUFFER];
    let mut by_full: HashMap<(u64, [u8; 32]), Vec<PathBuf>> = HashMap::new();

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

    let mut groups: Vec<DuplicateGroup> = by_full
        .into_iter()
        .filter(|(_, bucket)| bucket.len() >= 2)
        .map(|((size, digest), mut group_paths)| {
            sort_group_paths(&mut group_paths);
            DuplicateGroup {
                id: 0,
                hash_hex: hex_encode(&digest),
                size,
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

fn partial_hash(path: &Path, size: u64, buf: &mut [u8]) -> io::Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    hasher.update(size.to_le_bytes());
    let mut file = File::open(path)?;

    if size <= PARTIAL_CHUNK * 3 {
        loop {
            match file.read(buf) {
                Ok(0) => break,
                Ok(n) => hasher.update(&buf[..n]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    } else {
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
    }

    Ok(hasher.finalize().into())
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
    use crate::app::library::catalog;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tempfile::tempdir;

    fn write_bytes(path: &Path, data: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, data).unwrap();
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
        let size = 256 * 1024; // > 192 KiB (3 * 64 KiB)
        let data_a = vec![0x42u8; size];
        let mut data_b = vec![0x42u8; size];
        let mut data_c = vec![0x42u8; size];

        // Diff in middle 64 KiB chunk -> caught by Stage 2 (PartialHash)
        data_b[size / 2] = 0x99;
        // Diff between first and middle chunk (offset 80 KiB) -> caught by Stage 3 (FullHash)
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
        // Group with 3 copies of 2000 bytes -> 4000 bytes reclaimable
        let big_payload = vec![0xABu8; 2000];
        let g1_orig = dir.path().join("photo.jpg");
        let g1_copy1 = dir.path().join("photo (1).jpg");
        let g1_copy2 = dir.path().join("sub/photo copy.jpg");
        write_bytes(&g1_orig, &big_payload);
        write_bytes(&g1_copy1, &big_payload);
        write_bytes(&g1_copy2, &big_payload);

        // Group with 2 copies of 500 bytes -> 500 bytes reclaimable
        let small_payload = vec![0xCDu8; 500];
        let g2_a = dir.path().join("deep/nested/small.jpg");
        let g2_b = dir.path().join("small.jpg");
        write_bytes(&g2_a, &small_payload);
        write_bytes(&g2_b, &small_payload);

        // Unique file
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

        // Largest reclaimable group comes first with id 1
        assert_eq!(report.groups[0].id, 1);
        assert_eq!(report.groups[0].size, 2000);
        assert_eq!(report.groups[0].reclaimable_bytes(), 4000);
        assert_eq!(report.groups[0].paths[0], g1_orig);
        assert_eq!(report.groups[0].hash_hex.len(), 64);

        // Second group has id 2 and shallowest original first
        assert_eq!(report.groups[1].id, 2);
        assert_eq!(report.groups[1].size, 500);
        assert_eq!(report.groups[1].reclaimable_bytes(), 500);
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
    fn prune_removed_drops_singleton_groups_and_renumbers() {
        let mut report = DuplicateReport {
            path_snapshots: HashMap::new(),
            groups: vec![
                DuplicateGroup {
                    id: 1,
                    hash_hex: "aaa".into(),
                    size: 1000,
                    paths: vec![PathBuf::from("/a.jpg"), PathBuf::from("/a (1).jpg")],
                },
                DuplicateGroup {
                    id: 2,
                    hash_hex: "bbb".into(),
                    size: 500,
                    paths: vec![
                        PathBuf::from("/b.jpg"),
                        PathBuf::from("/b (1).jpg"),
                        PathBuf::from("/b (2).jpg"),
                    ],
                },
            ],
            scanned_files: 5,
            cancelled: false,
            warnings: Vec::new(),
        };

        let removed: HashSet<PathBuf> = [PathBuf::from("/a (1).jpg"), PathBuf::from("/b (2).jpg")]
            .into_iter()
            .collect();

        report.prune_removed(&removed);

        assert_eq!(report.groups.len(), 1);
        assert_eq!(report.groups[0].id, 1);
        assert_eq!(report.groups[0].hash_hex, "bbb");
        assert_eq!(report.groups[0].paths.len(), 2);
        assert_eq!(report.total_reclaimable_bytes(), 500);
    }

    #[test]
    fn copy_suffix_positive_and_negative_cases() {
        // High-confidence patterns
        assert_eq!(parse_copy_suffix("photo (1)"), Some(("photo".into(), 1)));
        assert_eq!(parse_copy_suffix("photo(2)"), Some(("photo".into(), 2)));
        assert_eq!(parse_copy_suffix("photo copy"), Some(("photo".into(), 1)));
        assert_eq!(parse_copy_suffix("photo copy 2"), Some(("photo".into(), 2)));
        assert_eq!(parse_copy_suffix("photo - Copy"), Some(("photo".into(), 1)));
        assert_eq!(
            parse_copy_suffix("photo - Copy (2)"),
            Some(("photo".into(), 2))
        );
        assert_eq!(parse_copy_suffix("photo_copy"), Some(("photo".into(), 1)));
        assert_eq!(parse_copy_suffix("photo-copy"), Some(("photo".into(), 1)));
        assert_eq!(parse_copy_suffix("photocopy"), None);

        // Base-verified dash/underscore numeric suffixes
        let group_dash = vec![PathBuf::from("/photo.jpg"), PathBuf::from("/photo-1.jpg")];
        assert!(!is_copy_named_in_group(&group_dash[0], &group_dash));
        assert!(is_copy_named_in_group(&group_dash[1], &group_dash));

        let group_underscore = vec![PathBuf::from("/photo.jpg"), PathBuf::from("/photo_1.jpg")];
        assert!(!is_copy_named_in_group(
            &group_underscore[0],
            &group_underscore
        ));
        assert!(is_copy_named_in_group(
            &group_underscore[1],
            &group_underscore
        ));

        let group_spaced_dash = vec![PathBuf::from("/photo.jpg"), PathBuf::from("/photo - 1.jpg")];
        assert!(is_copy_named_in_group(
            &group_spaced_dash[1],
            &group_spaced_dash
        ));

        // Strictly lower copy suffix rank also qualifies
        let group_numbered = vec![PathBuf::from("/photo-1.jpg"), PathBuf::from("/photo-2.jpg")];
        assert!(!is_copy_named_in_group(&group_numbered[0], &group_numbered));
        assert!(is_copy_named_in_group(&group_numbered[1], &group_numbered));

        // Safety test: IMG_0001.JPG in two subfolders must NOT flag either as copy-named
        let group_camera = vec![
            PathBuf::from("/a/IMG_0001.JPG"),
            PathBuf::from("/b/IMG_0001.JPG"),
        ];
        assert!(!is_copy_named_in_group(&group_camera[0], &group_camera));
        assert!(!is_copy_named_in_group(&group_camera[1], &group_camera));

        // Parenthesized counter without matching base stem must NOT be flagged
        let group_unrelated_paren = vec![
            PathBuf::from("/Portrait (1).jpg"),
            PathBuf::from("/Archive.jpg"),
        ];
        assert!(!is_copy_named_in_group(
            &group_unrelated_paren[0],
            &group_unrelated_paren
        ));
        assert!(!is_copy_named_in_group(
            &group_unrelated_paren[1],
            &group_unrelated_paren
        ));
    }

    #[test]
    fn prune_stale_or_removed_drops_group_when_file_is_edited_in_place() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.jpg");
        let b = dir.path().join("b.jpg");
        write_bytes(&a, b"exact-same-photo");
        write_bytes(&b, b"exact-same-photo");

        let mut report = scan_duplicates(&[a.clone(), b.clone()], || false, |_| {});
        assert_eq!(report.groups.len(), 1);
        assert!(
            report
                .find_changed_paths(&[a.clone(), b.clone()])
                .is_empty()
        );

        // Edit file b in place (different size)
        write_bytes(&b, b"edited-photo-with-more-bytes");
        assert_eq!(
            report.find_changed_paths(&[a.clone(), b.clone()]),
            vec![b.clone()]
        );

        let valid: HashSet<&Path> = [a.as_path(), b.as_path()].into_iter().collect();
        let pruned = report.prune_stale_or_removed(&valid);
        assert_eq!(pruned, 1);
        assert!(
            report.groups.is_empty(),
            "group should be dropped once only one unchanged file remains"
        );
    }

    #[test]
    fn copy_named_preset_never_selects_all_files_in_group() {
        let p1 = PathBuf::from("/dir/photo (1).jpg");
        let p2 = PathBuf::from("/dir/photo (2).jpg");
        let groups = vec![DuplicateGroup {
            id: 1,
            hash_hex: "abc".into(),
            size: 100,
            paths: vec![p1.clone(), p2.clone()],
        }];

        let selected = select_by_preset(&groups, DuplicateSelectPreset::CopyNamed, &HashMap::new());

        assert_eq!(selected.len(), 1);
        assert!(!selected.contains(&p1));
        assert!(selected.contains(&p2));
    }

    #[test]
    fn all_four_selection_presets_preserve_one_keeper() {
        let dir = tempdir().unwrap();
        let shallow = dir.path().join("long_original_name.jpg");
        let short_deep = dir.path().join("a/b/s.jpg");
        let rated_deep = dir.path().join("a/b/c/s (1).jpg");
        let rejected = dir.path().join("rej.jpg");
        for p in [&shallow, &short_deep, &rated_deep, &rejected] {
            write_bytes(p, b"identical-bytes");
        }

        let groups = vec![DuplicateGroup {
            id: 1,
            hash_hex: "deadbeef".into(),
            size: 15,
            paths: vec![
                shallow.clone(),
                short_deep.clone(),
                rated_deep.clone(),
                rejected.clone(),
            ],
        }];

        let mut edits = HashMap::new();
        edits.insert(
            rated_deep.clone(),
            catalog::Edit {
                added_at: None,
                rating: 5,
                rejected: false,
                rotation: 0,
            },
        );
        edits.insert(
            rejected.clone(),
            catalog::Edit {
                added_at: None,
                rating: 5,
                rejected: true,
                rotation: 0,
            },
        );

        // 0: CopyNamed selects only `rated (1).jpg`
        assert_eq!(
            DuplicateSelectPreset::from_index(0),
            Some(DuplicateSelectPreset::CopyNamed)
        );
        let sel_copy = select_by_preset(&groups, DuplicateSelectPreset::CopyNamed, &edits);
        assert_eq!(sel_copy.len(), 1);
        assert!(sel_copy.contains(&rated_deep));

        // 1: KeepShortestName keeps `s.jpg`
        let sel_short = select_by_preset(&groups, DuplicateSelectPreset::KeepShortestName, &edits);
        assert_eq!(sel_short.len(), 3);
        assert!(!sel_short.contains(&short_deep));

        // 2: KeepOldestOrShallowest keeps one of the shallowest files (`rej.jpg` vs `long_original_name.jpg`)
        let sel_shallow = select_by_preset(
            &groups,
            DuplicateSelectPreset::KeepOldestOrShallowest,
            &edits,
        );
        assert_eq!(sel_shallow.len(), 3);
        let kept_shallow: Vec<_> = groups[0]
            .paths
            .iter()
            .filter(|p| !sel_shallow.contains(*p))
            .collect();
        assert_eq!(kept_shallow.len(), 1);
        assert_eq!(path_depth(kept_shallow[0]), path_depth(&shallow));

        // 3: KeepHighestRated keeps 5-star non-rejected `rated (1).jpg`, NOT rejected 5-star `rej.jpg`
        let sel_rated = select_by_preset(&groups, DuplicateSelectPreset::KeepHighestRated, &edits);
        assert_eq!(sel_rated.len(), 3);
        assert!(!sel_rated.contains(&rated_deep));
        assert!(sel_rated.contains(&rejected));
    }

    #[test]
    fn format_bytes_formats_compactly() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(312 * 1024), "312 KB");
        assert_eq!(format_bytes((8.4 * 1024.0 * 1024.0) as u64), "8.4 MB");
        assert_eq!(
            format_bytes((1.2 * 1024.0 * 1024.0 * 1024.0) as u64),
            "1.2 GB"
        );
    }
}
