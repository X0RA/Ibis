use super::{catalog, catalog_db};
use crate::app::{AppWindow, PAGE_LIBRARY, State, state::rebuild_entry_index};
use crate::media;
use slint::ComponentHandle;
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

pub(crate) fn start_scan(window: &AppWindow, directory: PathBuf, state: Arc<Mutex<State>>) {
    let directory = crate::paths::canonicalize(&directory).unwrap_or(directory);
    let new_folder = window.get_folder().as_str() != directory.to_string_lossy();
    if new_folder {
        if window.get_viewer_open() {
            window.invoke_close_photo();
        }
        window.set_select_mode(false);
        window.set_selected_count(0);
        window.set_duplicate_mode(false);
        window.set_duplicate_modal_phase(0);
        window.set_duplicate_trash_confirm_open(false);
        window.set_organize_phase(0);
        window.set_undo_confirm_open(false);
    }
    window.set_scan_completed(0);
    window.set_scan_total(-1);
    window.set_busy(true);
    window.set_folder(directory.to_string_lossy().as_ref().into());
    window.set_status("Scanning…".into());
    let cancel = Arc::new(AtomicBool::new(false));
    let (id, recursive, metadata_epoch, edit_epoch, exif_decoder, scan_filter, write_metadata) = {
        let mut s = state.lock().unwrap();
        s.scan_id = s.scan_id.wrapping_add(1);
        s.incremental_gen = s.incremental_gen.wrapping_add(1);
        s.refresh_in_flight = false;
        s.scanning = true;
        if let Some(prev) = s.scan_cancel.replace(cancel.clone()) {
            prev.store(true, Ordering::Relaxed);
        }
        if new_folder {
            s.selection.exit();
            s.duplicate_mode = false;
            s.duplicate_modal_phase = 0;
            s.duplicate_report = None;
            s.duplicate_similar_index = None;
            s.duplicate_frozen_selection = None;
            s.duplicate_frozen_filtered = None;
            s.duplicate_last_preset = None;
            s.duplicate_scanning = false;
            s.duplicate_scan_id = s.duplicate_scan_id.wrapping_add(1);
            if let Some(cancel) = s.duplicate_cancel.take() {
                cancel.store(true, Ordering::Relaxed);
            }
            s.pre_dup_selection_active = false;
            s.pre_dup_selection_paths.clear();
            s.pending_dup_trash_confirm = None;
            s.organize_run_id = s.organize_run_id.wrapping_add(1);
            if let Some(cancel) = s.organize_cancel.take() {
                cancel.store(true, Ordering::Relaxed);
            }
            if let Some(gate) = s.organize_conflict_gate.take() {
                gate.cancel();
            }
        }
        (
            s.scan_id,
            s.recursive,
            s.metadata_epoch,
            s.edit_epoch,
            s.exif_decoder,
            s.scan_filter,
            s.settings.write_metadata,
        )
    };
    let weak = window.as_weak();
    std::thread::spawn(move || {
        let progress_window = weak.clone();
        let progress_state = state.clone();
        let result = media::scan_depth_cached(
            &directory,
            recursive,
            exif_decoder,
            scan_filter,
            Some(&cancel),
            catalog_db::scan_cache(),
            move |completed, total| {
                let state = progress_state.clone();
                let _ = progress_window.upgrade_in_event_loop(move |window| {
                    let s = state.lock().unwrap();
                    if s.scan_id != id || !s.scanning {
                        return;
                    }
                    window.set_scan_completed(completed.min(i32::MAX as usize) as i32);
                    window.set_scan_total(total.map_or(-1, |n| n.min(i32::MAX as usize) as i32));
                });
            },
        );
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        // Load first-seen timestamps AND edit records in batch off the UI thread.
        let (added, preloaded_edits) = if let Ok(report) = result.as_ref() {
            let paths: Vec<PathBuf> = report.images.iter().map(|e| e.path.clone()).collect();
            let added = catalog::added_at_batch(&paths);
            let edits = catalog::Edit::load_batch(&report.images, write_metadata, &added);
            (added, edits)
        } else {
            (HashMap::new(), HashMap::new())
        };
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let _ = weak.upgrade_in_event_loop(move |window| {
            let mut state = state.lock().unwrap();
            if state.scan_id != id {
                return;
            }
            state.scanning = false;
            window.set_busy(false);
            match result {
                Ok(mut report) => {
                    for warning in &report.warnings {
                        eprintln!("{warning}");
                    }
                    // Preserve any rating writes or write_metadata changes that landed while scanning.
                    let settings_changed = state.settings.write_metadata != write_metadata;
                    let mut rewritten_paths = HashSet::new();
                    for entry in &mut report.images {
                        if let Some(&(epoch, rating)) = state.metadata_writes.get(&entry.path)
                            && epoch > metadata_epoch
                        {
                            let meta = Arc::make_mut(&mut entry.metadata);
                            meta["Rating"] = serde_json::json!(rating);
                            meta["XMP-xmp:Rating"] = serde_json::json!(rating);
                            rewritten_paths.insert(entry.path.clone());
                        }
                    }
                    state
                        .metadata_writes
                        .retain(|_, (epoch, _)| *epoch > metadata_epoch);

                    // Track unchanged files across same-folder rescans so valid thumbnails stay warm.
                    let prev_signatures: HashMap<PathBuf, (Option<u64>, Option<i128>)> =
                        if new_folder {
                            HashMap::new()
                        } else {
                            state
                                .all
                                .iter()
                                .map(|e| (e.path.clone(), (e.file_size, e.mtime_ns)))
                                .collect()
                        };

                    let recent_local_edits: HashMap<PathBuf, catalog::Edit> = state
                        .edited_paths
                        .iter()
                        .filter(|&(_, &epoch)| epoch > edit_epoch)
                        .filter_map(|(path, _)| {
                            state.edits.get(path).map(|e| (path.clone(), e.clone()))
                        })
                        .collect();
                    state.edited_paths.retain(|_, epoch| *epoch > edit_epoch);

                    state.all = report.images;
                    rebuild_entry_index(&mut state);
                    if settings_changed {
                        state.edits = catalog::Edit::load_batch(
                            &state.all,
                            state.settings.write_metadata,
                            &added,
                        );
                    } else {
                        state.edits = preloaded_edits;
                        for path in rewritten_paths {
                            if let Some(&idx) = state.entry_index.get(&path)
                                && let Some(entry) = state.all.get(idx)
                            {
                                let edit = catalog::Edit::load(
                                    entry,
                                    state.settings.write_metadata,
                                    added.get(&path).copied().flatten(),
                                );
                                state.edits.insert(path, edit);
                            }
                        }
                        for (path, mut edit) in recent_local_edits {
                            if state.entry_index.contains_key(&path) {
                                if edit.added_at.is_none() {
                                    edit.added_at = added.get(&path).copied().flatten();
                                }
                                state.edits.insert(path, edit);
                            }
                        }
                    }
                    state.pairs = catalog::pairs(&state.all);
                    let State {
                        ref all,
                        ref mut duplicate_report,
                        ref mut duplicate_similar_index,
                        ..
                    } = *state;
                    let existing: HashSet<&std::path::Path> =
                        all.iter().map(|e| e.path.as_path()).collect();
                    if let Some(dup_report) = duplicate_report {
                        dup_report.prune_stale_or_removed(&existing);
                    }
                    if let Some(idx) = duplicate_similar_index {
                        idx.invalidate_stale(&existing);
                    }
                    if state.duplicate_mode {
                        crate::app::duplicates::ui::refresh_empty_hint(&mut state);
                    }
                    state.failed_thumbs.clear();
                    if new_folder {
                        state.thumbs.clear();
                        super::projection::thumb_cache_clear();
                    } else {
                        let unchanged: HashSet<PathBuf> = state
                            .all
                            .iter()
                            .filter(|e| {
                                prev_signatures.get(&e.path).is_some_and(|&(sz, mt)| {
                                    sz.is_some()
                                        && mt.is_some()
                                        && sz == e.file_size
                                        && mt == e.mtime_ns
                                })
                            })
                            .map(|e| e.path.clone())
                            .collect();
                        state.thumbs.retain(|p, _| unchanged.contains(p));
                        super::projection::thumb_cache_retain(&unchanged);
                    }
                    super::refresh_filter_options(&window, &mut state);
                    super::project(&window, &mut state);
                    let pending = state.pending_open.take();
                    let open = pending.as_ref().and_then(|p| {
                        state.entries.iter().position(|e| &e.path == p).or_else(|| {
                            state.pairs.get(p).and_then(|other| {
                                state.entries.iter().position(|e| &e.path == other)
                            })
                        })
                    });
                    let missing = state
                        .active
                        .as_ref()
                        .is_some_and(|p| !state.entry_index.contains_key(p));
                    let differs = open
                        .zip(pending.as_ref())
                        .is_some_and(|(i, p)| state.entries[i].path != *p);
                    drop(state);
                    if let Some(index) = open {
                        window.invoke_open_photo(index as i32);
                        if differs {
                            window.invoke_action("pair".into());
                        }
                    } else if missing && !window.get_viewer_from_import() {
                        window.invoke_close_photo();
                    } else if !window.get_viewer_open()
                        && window.get_active_page() == PAGE_LIBRARY
                        && window.get_duplicate_modal_phase() == 0
                        && !window.get_duplicate_trash_confirm_open()
                        && window.get_organize_phase() == 0
                        && !window.get_undo_confirm_open()
                    {
                        window.invoke_focus_library();
                    }
                }
                Err(error) => {
                    drop(state);
                    window.set_status(format!("Could not scan folder: {error}").into());
                }
            }
        });
    });
}

/// Re-inspect only the files reported by `notify` instead of rescanning the entire folder.
pub(crate) fn incremental_refresh(
    window: &AppWindow,
    directory: PathBuf,
    changed_paths: Vec<PathBuf>,
    state: Arc<Mutex<State>>,
) {
    let directory = crate::paths::canonicalize(&directory).unwrap_or(directory);
    let (
        scan_id,
        inc_gen,
        recursive,
        metadata_epoch,
        edit_epoch,
        exif_decoder,
        scan_filter,
        write_metadata,
        needs_full_rescan,
    ) = {
        let mut s = state.lock().unwrap();
        if s.scanning || s.refresh_in_flight {
            return;
        }
        // If any removed path is a deleted directory (matches a prefix of existing entries,
        // e.g. Remove(Any) on macOS FSEvents or Windows), fall back to a full rescan so
        // photos inside the deleted folder never remain as ghost entries.
        let deleted_dir = changed_paths.iter().any(|p| {
            !p.is_file()
                && !s.entry_index.contains_key(p)
                && s.all.iter().any(|e| e.path.starts_with(p))
        });
        if deleted_dir {
            (
                0,
                0,
                s.recursive,
                0,
                0,
                s.exif_decoder,
                s.scan_filter,
                false,
                true,
            )
        } else {
            s.refresh_in_flight = true;
            s.incremental_gen = s.incremental_gen.wrapping_add(1);
            (
                s.scan_id,
                s.incremental_gen,
                s.recursive,
                s.metadata_epoch,
                s.edit_epoch,
                s.exif_decoder,
                s.scan_filter,
                s.settings.write_metadata,
                false,
            )
        }
    };
    if needs_full_rescan {
        start_scan(window, directory, state);
        return;
    }
    let in_scope: Vec<PathBuf> = changed_paths
        .into_iter()
        .filter(|p| {
            if recursive {
                p.starts_with(&directory)
            } else {
                p.parent() == Some(directory.as_path())
            }
        })
        .collect();
    if in_scope.is_empty() {
        let mut s = state.lock().unwrap();
        if s.incremental_gen == inc_gen {
            s.refresh_in_flight = false;
        }
        return;
    }
    let weak = window.as_weak();
    std::thread::spawn(move || {
        let mut to_inspect = Vec::new();
        let mut removed = Vec::new();
        for path in in_scope {
            if path.is_file() {
                to_inspect.push(path);
            } else {
                removed.push(path);
            }
        }
        let report = if to_inspect.is_empty() {
            Ok(media::scanner::ScanReport::default())
        } else {
            media::inspect_paths(
                &directory,
                &to_inspect,
                exif_decoder,
                scan_filter,
                catalog_db::scan_cache(),
            )
        };
        let Ok(mut report) = report else {
            let mut s = state.lock().unwrap();
            if s.incremental_gen == inc_gen {
                s.refresh_in_flight = false;
            }
            return;
        };
        let inspected_paths: HashSet<PathBuf> =
            report.images.iter().map(|e| e.path.clone()).collect();
        for p in &to_inspect {
            if !inspected_paths.contains(p) {
                removed.push(p.clone());
            }
        }
        let paths: Vec<PathBuf> = report.images.iter().map(|e| e.path.clone()).collect();
        let added = catalog::added_at_batch(&paths);
        let edits = catalog::Edit::load_batch(&report.images, write_metadata, &added);

        let state_fallback = state.clone();
        if weak
            .upgrade_in_event_loop(move |window| {
                let mut s = state.lock().unwrap();
                if s.incremental_gen == inc_gen {
                    s.refresh_in_flight = false;
                }
                if s.scan_id != scan_id || s.incremental_gen != inc_gen || s.scanning {
                    return;
                }
                let settings_changed = s.settings.write_metadata != write_metadata;
                let mut changed = false;
                if !removed.is_empty() {
                    for p in &removed {
                        s.thumbs.remove(p);
                        s.failed_thumbs.remove(p);
                        super::projection::thumb_cache_remove(p);
                    }
                    if crate::app::state::remove_paths_from_state(&mut s, &removed) {
                        changed = true;
                    }
                }
                for mut entry in report.images.drain(..) {
                    let path = entry.path.clone();
                    let mut rewritten = false;
                    if let Some(&(epoch, rating)) = s.metadata_writes.get(&path)
                        && epoch > metadata_epoch
                    {
                        let meta = Arc::make_mut(&mut entry.metadata);
                        meta["Rating"] = serde_json::json!(rating);
                        meta["XMP-xmp:Rating"] = serde_json::json!(rating);
                        rewritten = true;
                    }
                    let locally_edited_during_refresh = s
                        .edited_paths
                        .get(&path)
                        .is_some_and(|&epoch| epoch > edit_epoch);
                    if !locally_edited_during_refresh {
                        if settings_changed || rewritten {
                            let edit = catalog::Edit::load(
                                &entry,
                                s.settings.write_metadata,
                                added.get(&path).copied().flatten(),
                            );
                            s.edits.insert(path.clone(), edit);
                        } else if let Some(edit) = edits.get(&path) {
                            s.edits.insert(path.clone(), edit.clone());
                        }
                    }
                    s.thumbs.remove(&path);
                    s.failed_thumbs.remove(&path);
                    super::projection::thumb_cache_remove(&path);
                    if let Some(&idx) = s.entry_index.get(&path)
                        && let Some(slot) = s.all.get_mut(idx)
                    {
                        *slot = entry;
                    } else {
                        s.all.push(entry);
                    }
                    changed = true;
                }
                if !changed {
                    return;
                }
                // Bump scan_id so any in-flight thumbnail decode of a pre-refresh file
                // cannot overwrite the refreshed entry's thumbnail.
                s.scan_id = s.scan_id.wrapping_add(1);
                rebuild_entry_index(&mut s);
                s.pairs = catalog::pairs(&s.all);
                let State {
                    ref all,
                    ref mut duplicate_report,
                    ref mut duplicate_similar_index,
                    ..
                } = *s;
                let existing: HashSet<&std::path::Path> =
                    all.iter().map(|e| e.path.as_path()).collect();
                if let Some(dup_report) = duplicate_report {
                    dup_report.prune_stale_or_removed(&existing);
                }
                if let Some(idx) = duplicate_similar_index {
                    idx.invalidate_stale(&existing);
                }
                if s.duplicate_mode {
                    crate::app::duplicates::ui::refresh_empty_hint(&mut s);
                }
                super::refresh_filter_options(&window, &mut s);
                super::project(&window, &mut s);
                let missing = s
                    .active
                    .as_ref()
                    .is_some_and(|p| !s.entry_index.contains_key(p));
                drop(s);
                if missing && window.get_viewer_open() && !window.get_viewer_from_import() {
                    window.invoke_close_photo();
                }
            })
            .is_err()
        {
            let mut s = state_fallback.lock().unwrap();
            if s.incremental_gen == inc_gen {
                s.refresh_in_flight = false;
            }
        }
    });
}
