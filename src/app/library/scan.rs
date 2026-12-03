use super::catalog;
use crate::app::{AppWindow, PAGE_LIBRARY, State};
use crate::media;
use slint::ComponentHandle;
use std::path::PathBuf;

pub(crate) fn start_scan(
    window: &AppWindow,
    directory: PathBuf,
    state: std::sync::Arc<std::sync::Mutex<State>>,
) {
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
    let (id, recursive, metadata_epoch, exif_decoder, scan_filter) = {
        let mut s = state.lock().unwrap();
        s.scan_id = s.scan_id.wrapping_add(1);
        s.scanning = true;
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
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            s.pre_dup_selection_active = false;
            s.pre_dup_selection_paths.clear();
            s.pending_dup_trash_confirm = None;
            s.organize_run_id = s.organize_run_id.wrapping_add(1);
            if let Some(cancel) = s.organize_cancel.take() {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if let Some(gate) = s.organize_conflict_gate.take() {
                gate.cancel();
            }
        }
        (
            s.scan_id,
            s.recursive,
            s.metadata_epoch,
            s.exif_decoder,
            s.scan_filter,
        )
    };
    let weak = window.as_weak();
    std::thread::spawn(move || {
        let progress_window = weak.clone();
        let progress_state = state.clone();
        let result = media::scan_depth_with_progress(
            &directory,
            recursive,
            exif_decoder,
            scan_filter,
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
        // Record imports off the UI thread; the event-loop callback only uses this map.
        let added: std::collections::HashMap<_, _> = result
            .as_ref()
            .ok()
            .into_iter()
            .flat_map(|report| &report.images)
            .map(|entry| (entry.path.clone(), catalog::added_at(&entry.path)))
            .collect();
        let _ = weak.upgrade_in_event_loop(move |window| {
            if state.lock().unwrap().scan_id != id {
                return;
            }
            state.lock().unwrap().scanning = false;
            window.set_busy(false);
            match result {
                Ok(mut report) => {
                    for warning in &report.warnings {
                        eprintln!("{warning}");
                    }
                    let mut state = state.lock().unwrap();
                    // A scan started before a save may contain the old rating.
                    for entry in &mut report.images {
                        if let Some(&(epoch, rating)) = state.metadata_writes.get(&entry.path)
                            && epoch > metadata_epoch
                        {
                            entry.metadata["Rating"] = serde_json::json!(rating);
                            entry.metadata["XMP-xmp:Rating"] = serde_json::json!(rating);
                        }
                    }
                    state
                        .metadata_writes
                        .retain(|_, (epoch, _)| *epoch > metadata_epoch);
                    state.all = report.images;
                    state.edits = state
                        .all
                        .iter()
                        .map(|e| {
                            (
                                e.path.clone(),
                                catalog::Edit::load(
                                    e,
                                    state.settings.write_metadata,
                                    added.get(&e.path).copied().flatten(),
                                ),
                            )
                        })
                        .collect();
                    state.pairs = catalog::pairs(&state.all);
                    let State {
                        ref all,
                        ref mut duplicate_report,
                        ref mut duplicate_similar_index,
                        ..
                    } = *state;
                    let existing: std::collections::HashSet<&std::path::Path> =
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
                    state.thumbs.clear();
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
                        .is_some_and(|p| !state.all.iter().any(|e| &e.path == p));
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
                Err(error) => window.set_status(format!("Could not scan folder: {error}").into()),
            }
        });
    });
}
