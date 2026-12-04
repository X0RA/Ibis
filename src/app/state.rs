use super::{catalog, duplicates, organize, selection, settings, sorting};
use crate::media::{self, ImageEntry};
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
};

pub(super) struct PendingDupTrashConfirm {
    pub(super) entries: Vec<ImageEntry>,
    pub(super) prev_index: Option<usize>,
    pub(super) affected_snapshots: HashMap<PathBuf, (u64, Option<std::time::SystemTime>)>,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) settings: settings::Settings,
    pub(super) settings_load_error: bool,
    pub(super) metadata_busy: bool,
    pub(super) metadata_epoch: u64,
    pub(super) metadata_writes: HashMap<PathBuf, (u64, i32)>,
    pub(super) edit_epoch: u64,
    pub(super) edited_paths: HashMap<PathBuf, u64>,
    pub(super) entries: Vec<ImageEntry>,
    pub(super) all: Vec<ImageEntry>,
    pub(super) entry_index: HashMap<PathBuf, usize>,
    pub(super) edits: HashMap<PathBuf, catalog::Edit>,
    pub(super) pairs: HashMap<PathBuf, PathBuf>,
    pub(super) positions: HashMap<PathBuf, usize>,
    pub(super) thumbs: HashMap<PathBuf, PathBuf>,
    pub(super) wanted: HashSet<PathBuf>,
    pub(super) failed_thumbs: HashSet<PathBuf>,
    pub(super) thumb_requests: Option<Arc<super::library::thumbnails::RequestQueue>>,
    pub(super) bands: Vec<(usize, usize, f32, f32)>,
    pub(super) date_offsets: Vec<f32>,
    pub(super) visible_bands: Option<Range<usize>>,
    pub(super) viewport_top: f32,
    pub(super) viewport_height: f32,
    pub(super) columns: usize,
    pub(super) row_height: f32,
    pub(super) strip_count: usize,
    pub(super) filter: catalog::Filter,
    pub(super) active: Option<PathBuf>,
    pub(super) preview_entry: Option<ImageEntry>,
    pub(super) preview_generation: u64,
    pub(super) pending_open: Option<PathBuf>,
    pub(super) recursive: bool,
    pub(super) cli_exif_decoder: Option<media::ExifDecoder>,
    pub(super) exif_decoder: media::ExifDecoder,
    pub(super) cli_scan_filter: Option<media::ScanFilter>,
    pub(super) scan_filter: media::ScanFilter,
    pub(super) scan_id: u64,
    pub(super) scanning: bool,
    pub(super) scan_cancel: Option<Arc<AtomicBool>>,
    pub(super) incremental_gen: u64,
    pub(super) refresh_in_flight: bool,
    pub(super) model_revision: u64,
    pub(super) requested_revision: u64,
    pub(super) library_dirty: bool,

    pub(super) selected: Option<usize>,
    pub(super) sort_column: sorting::Column,
    pub(super) descending: bool,

    pub(super) selection: selection::SelectionState,
    pub(super) duplicate_mode: bool,
    pub(super) duplicate_modal_phase: i32,
    pub(super) duplicate_mode_kind: duplicates::DuplicateModeKind,
    pub(super) duplicate_similar_options: duplicates::SimilarOptions,
    pub(super) duplicate_scope_kind: duplicates::ScanScopeKind,
    /// Frozen input paths captured before entering duplicate mode so Options/Rescan never
    /// lose the original Selection or Filtered scope.
    pub(super) duplicate_frozen_selection: Option<Vec<PathBuf>>,
    pub(super) duplicate_frozen_filtered: Option<Vec<PathBuf>>,
    /// Cached counts shown in the open setup modal (avoid recomputing on every slider tick).
    pub(super) duplicate_modal_counts: (usize, usize, usize),
    pub(super) duplicate_report: Option<duplicates::DuplicateReport>,
    pub(super) duplicate_similar_index: Option<duplicates::SimilarScanIndex>,
    pub(super) duplicate_empty_hint: String,
    pub(super) duplicate_last_preset: Option<duplicates::DuplicateSelectPreset>,
    pub(super) duplicate_scanning: bool,
    pub(super) duplicate_scan_id: u64,
    pub(super) duplicate_cancel: Option<Arc<AtomicBool>>,
    pub(super) pre_dup_group_mode: i32,
    pub(super) pre_dup_pair_files: bool,
    pub(super) pre_dup_sort_column: sorting::Column,
    pub(super) pre_dup_descending: bool,
    pub(super) pre_dup_selection_active: bool,
    pub(super) pre_dup_selection_paths: HashSet<PathBuf>,
    pub(super) pending_dup_trash_confirm: Option<PendingDupTrashConfirm>,

    pub(super) organize_run_id: u64,
    pub(super) organize_cancel: Option<Arc<AtomicBool>>,
    pub(super) organize_conflict_gate: Option<Arc<organize::OrganizeConflictGate>>,
}

pub fn sort_entries(s: &mut State, column: sorting::Column, descending: bool) {
    match column {
        sorting::Column::Rating => sorting::sort_by_optional(&mut s.entries, descending, |e| {
            Some(s.edits.get(&e.path).map_or(0, |edit| edit.rating))
        }),
        sorting::Column::Added => sorting::sort_by_optional(&mut s.entries, descending, |e| {
            s.edits.get(&e.path).and_then(|edit| edit.added_at)
        }),
        _ => sorting::sort(&mut s.entries, column, descending),
    }
}

pub(crate) fn rebuild_entry_index(s: &mut State) {
    s.entry_index.clear();
    s.entry_index.reserve(s.all.len());
    for (idx, entry) in s.all.iter().enumerate() {
        s.entry_index.insert(entry.path.clone(), idx);
    }
}

pub(crate) fn resolve_entry_by_path<'a>(s: &'a State, raw_path: &str) -> Option<&'a ImageEntry> {
    if raw_path.is_empty() {
        return None;
    }
    let path = std::path::Path::new(raw_path);
    if let Some(&idx) = s.positions.get(path)
        && let Some(entry) = s.entries.get(idx)
        && entry.path == path
    {
        return Some(entry);
    }
    if let Some(&idx) = s.entry_index.get(path)
        && let Some(entry) = s.all.get(idx)
        && entry.path == path
    {
        return Some(entry);
    }
    s.all.iter().find(|entry| entry.path == path)
}

pub(crate) fn remove_paths_from_state(s: &mut State, paths: &[PathBuf]) -> bool {
    if paths.is_empty() {
        return false;
    }
    let set: std::collections::HashSet<&std::path::Path> =
        paths.iter().map(PathBuf::as_path).collect();
    let owned_set: std::collections::HashSet<PathBuf> = paths.iter().cloned().collect();
    let before = s.all.len();
    s.all.retain(|e| !set.contains(e.path.as_path()));
    let changed = s.all.len() != before;
    for path in paths {
        s.edits.remove(path);
        s.thumbs.remove(path);
        super::library::projection::thumb_cache_remove(path);
        s.failed_thumbs.remove(path);
        s.wanted.remove(path);
        s.metadata_writes.remove(path);
        s.edited_paths.remove(path);
        s.selection.selected.remove(path);
        if s.selection.anchor.as_ref() == Some(path) {
            s.selection.anchor = None;
        }
        if s.active.as_ref() == Some(path) {
            s.active = None;
        }
    }
    if let Some(ref mut report) = s.duplicate_report {
        report.prune_removed(&owned_set);
    }
    if let Some(ref mut index) = s.duplicate_similar_index {
        index.mark_removed(&owned_set);
    }
    if s.duplicate_mode {
        duplicates::ui::refresh_empty_hint(s);
    }
    // Keep `pre_dup_selection_paths` intact across Trash so Trash -> Undo -> Exit still
    // restores the original selection; exit filters against current `s.all`.
    if changed {
        rebuild_entry_index(s);
        s.pairs = catalog::pairs(&s.all);
    }
    changed
}

#[cfg(test)]
fn restore_entry_in_state(s: &mut State, entry: ImageEntry, edit: Option<catalog::Edit>) {
    restore_entries_in_state(s, vec![(entry, edit)]);
}

pub(crate) fn restore_entries_in_state(
    s: &mut State,
    items: Vec<(ImageEntry, Option<catalog::Edit>)>,
) {
    if items.is_empty() {
        return;
    }
    let mut existing: std::collections::HashSet<PathBuf> =
        s.all.iter().map(|e| e.path.clone()).collect();
    let mut restored_paths = Vec::with_capacity(items.len());
    for (entry, edit) in items {
        let path = entry.path.clone();
        restored_paths.push(path.clone());
        if existing.insert(path.clone()) {
            s.all.push(entry);
        }
        if let Some(edit) = edit {
            s.edits.insert(path.clone(), edit);
        }
        s.failed_thumbs.remove(&path);
    }
    rebuild_entry_index(s);
    s.pairs = catalog::pairs(&s.all);
    if s.duplicate_mode {
        let refreshed = {
            let State {
                ref all,
                ref edits,
                ref pairs,
                duplicate_similar_options,
                ref mut duplicate_similar_index,
                ..
            } = *s;
            duplicate_similar_index.as_mut().and_then(|index| {
                if !index.restore_paths(&restored_paths) {
                    return None;
                }
                let existing: HashSet<&std::path::Path> =
                    all.iter().map(|e| e.path.as_path()).collect();
                index.invalidate_stale(&existing);
                Some(index.regroup(duplicate_similar_options, all, edits, pairs))
            })
        };
        if let Some(report) = refreshed {
            duplicates::ui::apply_regroup_selection(s, &report);
            s.duplicate_report = Some(report);
            duplicates::ui::refresh_empty_hint(s);
        }
    }
}

pub(crate) fn apply_moved_paths_in_state(
    s: &mut State,
    current_folder: &std::path::Path,
    moved: &[(PathBuf, PathBuf)],
) -> bool {
    if moved.is_empty() {
        return false;
    }
    let mut kept_moves: HashMap<PathBuf, PathBuf> = HashMap::new();
    let mut removed = Vec::new();
    for (source, target) in moved {
        let keep = !current_folder.as_os_str().is_empty()
            && if s.recursive {
                target.starts_with(current_folder)
            } else {
                target.parent() == Some(current_folder)
            };
        if keep {
            kept_moves.insert(source.clone(), target.clone());
        } else {
            removed.push(source.clone());
        }
    }
    // Remove out-of-library moves FIRST against original paths so a chained move
    // (B -> outside library, A -> B) removes old B without deleting incoming A -> B.
    let mut changed = remove_paths_from_state(s, &removed);
    if !kept_moves.is_empty() {
        let mut applied_moves: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut applied_map: HashMap<PathBuf, PathBuf> = HashMap::new();
        for entry in &mut s.all {
            if let Some(target) = kept_moves.get(&entry.path) {
                let source = std::mem::replace(&mut entry.path, target.clone());
                applied_map.insert(source.clone(), target.clone());
                applied_moves.push((source, target.clone()));
                changed = true;
            }
        }
        // Two-phase extract then insert so chained/swapped moves (B->C, A->B) never clobber state.
        let moved_edits: Vec<_> = applied_moves
            .iter()
            .filter_map(|(src, dst)| s.edits.remove(src).map(|v| (dst.clone(), v)))
            .collect();
        for (dst, v) in moved_edits {
            s.edits.insert(dst, v);
        }
        let moved_thumbs: Vec<_> = applied_moves
            .iter()
            .filter_map(|(src, dst)| s.thumbs.remove(src).map(|v| (dst.clone(), v)))
            .collect();
        for (dst, v) in moved_thumbs {
            s.thumbs.insert(dst, v);
        }
        super::library::projection::thumb_cache_rename_batch(&applied_moves);
        let moved_failed: Vec<_> = applied_moves
            .iter()
            .filter(|(src, _)| s.failed_thumbs.remove(src))
            .map(|(_, dst)| dst.clone())
            .collect();
        for dst in moved_failed {
            s.failed_thumbs.insert(dst);
        }
        let moved_wanted: Vec<_> = applied_moves
            .iter()
            .filter(|(src, _)| s.wanted.remove(src))
            .map(|(_, dst)| dst.clone())
            .collect();
        for dst in moved_wanted {
            s.wanted.insert(dst);
        }
        let moved_writes: Vec<_> = applied_moves
            .iter()
            .filter_map(|(src, dst)| s.metadata_writes.remove(src).map(|v| (dst.clone(), v)))
            .collect();
        for (dst, v) in moved_writes {
            s.metadata_writes.insert(dst, v);
        }
        let moved_edited: Vec<_> = applied_moves
            .iter()
            .filter_map(|(src, dst)| s.edited_paths.remove(src).map(|v| (dst.clone(), v)))
            .collect();
        for (dst, v) in moved_edited {
            s.edited_paths.insert(dst, v);
        }
        if let Some(active) = s.active.as_ref()
            && let Some(target) = applied_map.get(active)
        {
            s.active = Some(target.clone());
        }
        let moved_selected: Vec<_> = applied_moves
            .iter()
            .filter(|(src, _)| s.selection.selected.remove(src))
            .map(|(_, dst)| dst.clone())
            .collect();
        for dst in moved_selected {
            s.selection.selected.insert(dst);
        }
        if let Some(anchor) = s.selection.anchor.as_ref()
            && let Some(target) = applied_map.get(anchor)
        {
            s.selection.anchor = Some(target.clone());
        }
        let moved_pre_dup: Vec<_> = applied_moves
            .iter()
            .filter(|(src, _)| s.pre_dup_selection_paths.remove(src))
            .map(|(_, dst)| dst.clone())
            .collect();
        for dst in moved_pre_dup {
            s.pre_dup_selection_paths.insert(dst);
        }
        if let Some(ref mut report) = s.duplicate_report {
            report.rename_paths(&applied_map);
        }
        if let Some(ref mut index) = s.duplicate_similar_index {
            index.rename_paths(&applied_map);
        }
        if let Some(ref mut scope_paths) = s.duplicate_frozen_selection {
            for p in scope_paths {
                if let Some(target) = applied_map.get(p) {
                    *p = target.clone();
                }
            }
        }
        if let Some(ref mut scope_paths) = s.duplicate_frozen_filtered {
            for p in scope_paths {
                if let Some(target) = applied_map.get(p) {
                    *p = target.clone();
                }
            }
        }
    }
    if changed {
        rebuild_entry_index(s);
        s.pairs = catalog::pairs(&s.all);
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(date: Option<chrono::DateTime<chrono::Utc>>) -> ImageEntry {
        ImageEntry {
            path: PathBuf::from("a.jpg"),
            format: "JPEG".into(),
            orientation: 1,
            video: false,
            date,
            metadata: Arc::new(serde_json::json!({})),
            source: "EXIF",
            file_size: None,
            mtime_ns: None,
        }
    }

    #[test]
    fn in_place_remove_restore_and_move_preserve_state_and_pairs() {
        let dir = PathBuf::from("/shoot");
        let mut jpg = entry(None);
        jpg.path = dir.join("IMG_001.JPG");
        jpg.format = "JPEG".into();
        let mut raw = entry(None);
        raw.path = dir.join("IMG_001.RAF");
        raw.format = "RAF".into();
        let mut other = entry(None);
        other.path = dir.join("IMG_002.JPG");
        other.format = "JPEG".into();

        let mut state = State {
            all: vec![jpg.clone(), raw.clone(), other.clone()],
            recursive: true,
            ..Default::default()
        };
        state.edits.insert(
            jpg.path.clone(),
            catalog::Edit {
                rating: 4,
                ..Default::default()
            },
        );
        state
            .thumbs
            .insert(jpg.path.clone(), PathBuf::from("/cache/1.jpg"));
        state
            .thumbs
            .insert(other.path.clone(), PathBuf::from("/cache/2.jpg"));
        state.pairs = catalog::pairs(&state.all);
        assert_eq!(state.pairs.len(), 2);

        // Remove paired JPEG -> RAW remains, pair clears, unrelated thumb stays cached
        let saved_edit = state.edits.get(&jpg.path).cloned();
        assert!(remove_paths_from_state(&mut state, &[jpg.path.clone()]));
        assert_eq!(state.all.len(), 2);
        assert!(state.pairs.is_empty());
        assert!(!state.thumbs.contains_key(&jpg.path));
        assert!(state.thumbs.contains_key(&other.path));

        // Restore JPEG -> pair and edit return without duplicates
        restore_entry_in_state(&mut state, jpg.clone(), saved_edit);
        assert_eq!(state.all.len(), 3);
        assert_eq!(state.pairs.len(), 2);
        assert_eq!(state.edits[&jpg.path].rating, 4);

        // Move into a subfolder while recursive -> updated in-place
        let sub_target = dir.join("Rejected").join("IMG_002.JPG");
        assert!(apply_moved_paths_in_state(
            &mut state,
            &dir,
            &[(other.path.clone(), sub_target.clone())]
        ));
        assert!(state.all.iter().any(|e| e.path == sub_target));
        assert!(!state.all.iter().any(|e| e.path == other.path));
        assert!(state.thumbs.contains_key(&sub_target));

        // Move outside the open folder -> removed cleanly
        let outside = PathBuf::from("/elsewhere/IMG_002.JPG");
        assert!(apply_moved_paths_in_state(
            &mut state,
            &dir,
            &[(sub_target.clone(), outside)]
        ));
        assert_eq!(state.all.len(), 2);
        assert!(!state.thumbs.contains_key(&sub_target));
    }

    #[test]
    fn context_target_path_resolution_survives_reorder_and_filtering() {
        let dir = PathBuf::from("/tmp/ibis_context_test");
        let mut file_a = entry(None);
        file_a.path = dir.join("A.JPG");
        file_a.format = "JPEG".into();
        let mut file_b = entry(None);
        file_b.path = dir.join("B.JPG");
        file_b.format = "JPEG".into();

        let mut state = State {
            all: vec![file_b.clone()],
            entries: vec![file_b.clone()],
            ..Default::default()
        };
        state.positions.insert(file_b.path.clone(), 0);

        let captured_path = file_b.path.to_string_lossy().into_owned();
        assert_eq!(
            resolve_entry_by_path(&state, &captured_path).map(|e| &e.path),
            Some(&file_b.path)
        );

        // Simulate a background watcher rescan inserting file_a ahead of file_b at index 0.
        state.all.insert(0, file_a.clone());
        state.entries = vec![file_a.clone(), file_b.clone()];
        state.positions.clear();
        for (idx, entry) in state.entries.iter().enumerate() {
            state.positions.insert(entry.path.clone(), idx);
        }

        // Resolving the captured path must still point to file_b, never file_a.
        assert_eq!(state.entries[0].path, file_a.path);
        assert_eq!(
            resolve_entry_by_path(&state, &captured_path).map(|e| &e.path),
            Some(&file_b.path)
        );

        // Even if a pending filter hides file_b from the projected list, it still resolves to file_b.
        state.entries = vec![file_a.clone()];
        state.positions.clear();
        state.positions.insert(file_a.path.clone(), 0);
        assert_eq!(
            resolve_entry_by_path(&state, &captured_path).map(|e| &e.path),
            Some(&file_b.path)
        );

        // Once removed from the catalog altogether, resolution returns None instead of hitting another file.
        remove_paths_from_state(&mut state, std::slice::from_ref(&file_b.path));
        assert!(resolve_entry_by_path(&state, &captured_path).is_none());
    }
}
