use super::{
    LibraryCtx,
    catalog::{self, Edit},
    filter::refresh_filter_options,
    projection::{project_with_selection, selection, update_row},
    sorting,
    watcher::{
        SuppressGuard, TrashUndoEntry, UndoAction, WATCH_SUPPRESS_TTL, WatcherSuppressor,
        exiftool_temp_path,
    },
};
use crate::app::{
    AppWindow, ContextItem, State, convert, file_actions, organize,
    state::{
        apply_moved_paths_in_state, remove_paths_from_state, resolve_entry_by_path,
        restore_entries_in_state,
    },
    viewer::{self, video},
};
use crate::media::ImageEntry;
use slint::ComponentHandle;
use std::{
    cell::RefCell,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

pub(super) fn wire_actions(w: &AppWindow, ctx: &LibraryCtx) {
    let state = &ctx.state;
    let operation = &ctx.operation;
    let suppressor = &ctx.suppressor;
    let undo = &ctx.undo;
    let clipboard = &ctx.clipboard;
    let viewer = &ctx.viewer;
    let player = &ctx.player;
    {
        let weak = w.as_weak();
        let s = state.clone();
        let operation = operation.clone();
        let suppressor = suppressor.clone();
        w.on_set_rating(move |rating| {
            if let Some(w) = weak.upgrade() {
                if w.get_viewer_from_import() {
                    return;
                }
                if operation.get() {
                    notice(&w, Err("File operation in progress".into()));
                    return;
                }
                edit(&w, &s, &suppressor, None, true, |e| {
                    e.rating = rating.clamp(0, 5);
                });
            }
        });
    }
    {
        let s = state.clone();
        w.on_context_item_info(move |path| {
            let s = s.lock().unwrap();
            let Some(entry) = resolve_entry_by_path(&s, path.as_str()) else {
                return ContextItem::default();
            };
            let edit = s.edits.get(&entry.path).cloned().unwrap_or_default();
            let name = entry
                .path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let dimensions_label = catalog::dimensions(entry)
                .map(|(w, h)| format!("{w} × {h}"))
                .unwrap_or_default();
            let camera_label = catalog::camera_label(entry);
            let format_label = entry.format.trim().to_string();
            ContextItem {
                path: entry.path.to_string_lossy().as_ref().into(),
                name: name.into(),
                rating: edit.rating,
                rejected: edit.rejected,
                dimensions_label: dimensions_label.into(),
                camera_label: camera_label.into(),
                format_label: format_label.into(),
            }
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        w.on_context_open(move |path| {
            let Some(w) = weak.upgrade() else { return };
            let index = {
                let s = s.lock().unwrap();
                let target = std::path::Path::new(path.as_str());
                s.positions
                    .get(target)
                    .copied()
                    .filter(|&i| s.entries.get(i).is_some_and(|e| e.path == target))
            };
            if let Some(index) = index {
                w.set_library_selection(index as i32);
                w.invoke_open_photo(index as i32);
            }
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        let operation = operation.clone();
        let suppressor = suppressor.clone();
        w.on_context_rate(move |path, rating| {
            let Some(w) = weak.upgrade() else { return };
            if operation.get() {
                notice(&w, Err("File operation in progress".into()));
                return;
            }
            let target = {
                let s = s.lock().unwrap();
                resolve_entry_by_path(&s, path.as_str()).map(|e| e.path.clone())
            };
            if let Some(path) = target {
                edit(&w, &s, &suppressor, Some(path), true, |e| {
                    e.rating = rating.clamp(0, 5);
                });
            }
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        let operation = operation.clone();
        let suppressor = suppressor.clone();
        w.on_context_toggle_reject(move |path| {
            let Some(w) = weak.upgrade() else { return };
            if operation.get() {
                notice(&w, Err("File operation in progress".into()));
                return;
            }
            let target = {
                let s = s.lock().unwrap();
                resolve_entry_by_path(&s, path.as_str()).map(|e| e.path.clone())
            };
            if let Some(path) = target {
                edit(&w, &s, &suppressor, Some(path), true, |e| {
                    e.rejected = !e.rejected;
                });
            }
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        let operation = operation.clone();
        let suppressor = suppressor.clone();
        w.on_context_rotate(move |path| {
            let Some(w) = weak.upgrade() else { return };
            if operation.get() {
                notice(&w, Err("File operation in progress".into()));
                return;
            }
            let target = {
                let s = s.lock().unwrap();
                resolve_entry_by_path(&s, path.as_str()).map(|e| e.path.clone())
            };
            if let Some(path) = target {
                edit(&w, &s, &suppressor, Some(path), false, |e| {
                    e.rotation = (e.rotation + 1) % 4;
                });
            }
        });
    }

    {
        let weak = w.as_weak();
        let s = state.clone();
        let undo = undo.clone();
        let busy = operation.clone();
        let clipboard = clipboard.clone();
        let suppressor = suppressor.clone();
        w.on_context_action(move |action, path| {
            let Some(w) = weak.upgrade() else { return };
            if busy.get() || s.lock().unwrap().metadata_busy {
                w.set_action_status("File operation in progress…".into());
                return;
            }
            let (entry, prev_index) = {
                let s = s.lock().unwrap();
                let Some(entry) = resolve_entry_by_path(&s, path.as_str()).cloned() else {
                    return;
                };
                let prev_index = s.positions.get(&entry.path).copied();
                (entry, prev_index)
            };
            match action.as_str() {
                "copy-path" => {
                    let result = copy_text_to_clipboard(&clipboard, &entry.path.to_string_lossy());
                    notice(&w, result.map(|_| "Copied path".to_string()));
                    if w.get_viewer_open() {
                        w.invoke_focus_viewer();
                    } else {
                        w.invoke_focus_library();
                    }
                }
                "reveal" => {
                    notice(
                        &w,
                        file_actions::reveal(&entry.path).map(|_| "Opened in file manager".into()),
                    );
                }
                "trash" => {
                    trash_entry(&w, &s, &undo, &busy, &suppressor, entry, prev_index);
                }
                _ => {}
            }
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        let undo = undo.clone();
        let busy = operation.clone();
        let clipboard = clipboard.clone();
        let suppressor = suppressor.clone();
        let viewer = viewer.clone();
        let player = player.clone();
        w.on_action(move |action| {
            let Some(w) = weak.upgrade() else { return };
            let action = action.as_str();
            if w.get_viewer_from_import() {
                if action == "rotate" {
                    let turns = (w.get_rotation() + 1) % 4;
                    w.set_rotation(turns);
                    if w.get_is_video() {
                        w.invoke_video_rotate(turns);
                    }
                    w.invoke_focus_viewer();
                    return;
                }
                if action == "copy-image" {
                    copy_image_to_clipboard_async(&w, &clipboard, w.get_rotation());
                    w.invoke_focus_viewer();
                }
                return;
            }
            if busy.get() || s.lock().unwrap().metadata_busy {
                w.set_action_status("File operation in progress…".into());
                return;
            }
            if action == "rotate" {
                edit(&w, &s, &suppressor, None, false, |e| {
                    e.rotation = (e.rotation + 1) % 4
                });
                if w.get_viewer_open() {
                    w.invoke_focus_viewer();
                } else {
                    w.invoke_focus_library();
                }
                return;
            }
            if action == "reject" {
                edit(&w, &s, &suppressor, None, true, |e| {
                    e.rejected = !e.rejected
                });
                if w.get_viewer_open() {
                    w.invoke_focus_viewer();
                } else {
                    w.invoke_focus_library();
                }
                return;
            }
            let entry = {
                let s = s.lock().unwrap();
                if w.get_viewer_open() {
                    s.active
                        .as_ref()
                        .and_then(|p| s.all.iter().find(|e| &e.path == p))
                        .cloned()
                } else {
                    usize::try_from(w.get_library_selection())
                        .ok()
                        .and_then(|i| s.entries.get(i))
                        .cloned()
                }
            };
            if action == "pair" {
                let mut s = s.lock().unwrap();
                let paired = s
                    .active
                    .as_ref()
                    .and_then(|p| s.pairs.get(p))
                    .and_then(|p| s.all.iter().find(|e| &e.path == p))
                    .cloned();
                if let Some(entry) = paired {
                    s.active = Some(entry.path.clone());
                    selection(&w, &mut s, &entry);
                    w.set_photo_title(
                        entry
                            .path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .as_ref()
                            .into(),
                    );
                    w.set_photo_revision(w.get_photo_revision().wrapping_add(1));
                    viewer.open(&w, &entry, vec![], w.get_full_quality());
                    w.invoke_focus_viewer();
                }
                return;
            }
            if action == "copy-path" || action == "copy-image" {
                let Some(entry) = entry else { return };
                if action == "copy-path" {
                    let result = copy_text_to_clipboard(&clipboard, &entry.path.to_string_lossy());
                    notice(&w, result.map(|_| "Copied path".to_string()));
                } else {
                    copy_image_to_clipboard_async(&w, &clipboard, w.get_rotation());
                }
                if w.get_viewer_open() {
                    w.invoke_focus_viewer();
                } else {
                    w.invoke_focus_library();
                }
                return;
            }
            if action == "reveal" {
                if let Some(entry) = entry {
                    notice(
                        &w,
                        file_actions::reveal(&entry.path).map(|_| "Opened in file manager".into()),
                    );
                }
                return;
            }
            if action == "undo" {
                let peek_organize = {
                    let stack = undo.borrow();
                    match stack.last() {
                        None => {
                            notice(&w, Ok("Nothing to undo".into()));
                            return;
                        }
                        Some(UndoAction::Organize(rec)) => Some((
                            rec.action == organize::OrganizeAction::Copy,
                            rec.items.len(),
                            rec.destination.to_string_lossy().into_owned(),
                        )),
                        Some(UndoAction::Convert(_)) | Some(UndoAction::Trash(_)) => None,
                    }
                };
                if let Some((is_copy, count, dest)) = peek_organize {
                    if w.get_viewer_open() {
                        w.invoke_close_photo();
                    }
                    w.set_undo_confirm_is_copy(is_copy);
                    w.set_undo_confirm_count(count as i32);
                    w.set_undo_confirm_destination(dest.into());
                    let detail = if is_copy {
                        format!(
                            "Remove {count} unmodified {} from the destination folder? Original files will not be touched.",
                            if count == 1 { "copy" } else { "copies" }
                        )
                    } else {
                        format!(
                            "Move {count} {} back to original folders? Any file whose original path is now occupied will be skipped.",
                            if count == 1 { "file" } else { "files" }
                        )
                    };
                    w.set_undo_confirm_detail(detail.into());
                    w.set_undo_confirm_open(true);
                    return;
                }
                if matches!(undo.borrow().last(), Some(UndoAction::Convert(_))) {
                    let Some(UndoAction::Convert(rec)) = undo.borrow_mut().pop() else {
                        return;
                    };
                    busy.set(true);
                    let weak_done = w.as_weak();
                    let s_done = s.clone();
                    let undo_done = undo.clone();
                    let busy_done = busy.clone();
                    let sup_worker = suppressor.clone();
                    let (tx, rx) = std::sync::mpsc::channel();
                    std::thread::spawn(move || {
                        let res = convert::undo_convert(&rec, |paths| {
                            SuppressGuard::new(sup_worker.clone(), paths, WATCH_SUPPRESS_TTL)
                        });
                        let _ = tx.send(res);
                    });
                    crate::app::poll_channel_25ms(weak_done, rx, move |w, res| {
                        busy_done.set(false);
                        let current_folder = PathBuf::from(w.get_folder().as_str());
                        if !res.removed_targets.is_empty() || !res.restored_entries.is_empty() {
                            let mut s = s_done.lock().unwrap();
                            for p in &res.removed_targets {
                                if let Some(png) = s.thumbs.remove(p) {
                                    let _ = std::fs::remove_file(png);
                                }
                                super::projection::thumb_cache_remove(p);
                            }
                            remove_paths_from_state(&mut s, &res.removed_targets);
                            let restored_in_folder: Vec<_> = res
                                .restored_entries
                                .into_iter()
                                .filter(|(_, _, folder)| *folder == current_folder)
                                .map(|(entry, edit, _)| (entry, edit))
                                .collect();
                            restore_entries_in_state(&mut s, restored_in_folder);
                            refresh_filter_options(&w, &mut s);
                            project_with_selection(&w, &mut s, None, None);
                        }
                        if !res.remaining.is_empty() {
                            undo_done.borrow_mut().push(UndoAction::Convert(
                                convert::ConvertUndoRecord {
                                    items: res.remaining,
                                },
                            ));
                        }
                        if res.failed > 0 || res.skipped > 0 {
                            notice(
                                &w,
                                Err(res.first_error.unwrap_or_else(|| {
                                    format!(
                                        "Restored {} · {} skipped · {} failed",
                                        res.restored, res.skipped, res.failed
                                    )
                                })),
                            );
                        } else {
                            let count = res.restored.max(1);
                            notice(
                                &w,
                                Ok(if count == 1 {
                                    "Undid conversion and restored original".into()
                                } else {
                                    format!("Undid conversion and restored {count} originals")
                                }),
                            );
                        }
                    });
                    return;
                }
                let Some(UndoAction::Trash(batch)) = undo.borrow_mut().pop() else {
                    return;
                };
                busy.set(true);
                let weak_done = w.as_weak();
                let s_done = s.clone();
                let undo_done = undo.clone();
                let busy_done = busy.clone();
                let viewer_done = viewer.clone();
                let sup_worker = suppressor.clone();
                let all_paths: Vec<PathBuf> =
                    batch.iter().map(|r| r.entry.path.clone()).collect();
                let guard = SuppressGuard::new(sup_worker, all_paths, WATCH_SUPPRESS_TTL);
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let _guard = guard;
                    let mut restored = Vec::new();
                    let mut remaining = Vec::new();
                    let mut first_error = None;
                    for record in batch.into_iter().rev() {
                        // Restore collision errors never overwrite an existing file.
                        match file_actions::undo(record.items.clone()) {
                            Ok(()) => restored.push(record),
                            Err(err) => {
                                if first_error.is_none() {
                                    first_error = Some(err);
                                }
                                remaining.push(record);
                            }
                        }
                    }
                    let _ = tx.send((restored, remaining, first_error));
                });
                crate::app::poll_channel_25ms(weak_done, rx, move |w, (restored, mut remaining, first_error)| {
                    busy_done.set(false);
                    let current_folder = PathBuf::from(w.get_folder().as_str());
                    let restored_count = restored.len();
                    let mut restored_in_folder = Vec::new();
                    let mut last_path = None;
                    for record in restored {
                        if current_folder == record.folder {
                            last_path = Some(record.entry.path.clone());
                            restored_in_folder.push((record.entry, record.edit));
                        }
                    }
                    let mut restored_viewer_idx = None;
                    let mut restored_exact_entry = None;
                    if !restored_in_folder.is_empty() {
                        let mut s = s_done.lock().unwrap();
                        restore_entries_in_state(&mut s, restored_in_folder);
                        refresh_filter_options(&w, &mut s);
                        project_with_selection(&w, &mut s, last_path.clone(), None);
                        if w.get_viewer_open() && !w.get_viewer_from_import() {
                            restored_viewer_idx = s.selected;
                            if let Some(ref target) = last_path
                                && let Some(idx) = restored_viewer_idx
                                && s.entries.get(idx).is_some_and(|e| &e.path != target)
                            {
                                restored_exact_entry =
                                    s.all.iter().find(|e| &e.path == target).cloned();
                            }
                        }
                    }
                    if let Some(idx) = restored_viewer_idx {
                        w.invoke_open_photo(idx as i32);
                        // If the restored file is a hidden paired RAW, switch the viewer back to
                        // that exact RAW entry rather than leaving it on the paired JPEG row.
                        if let Some(exact) = restored_exact_entry {
                            let mut s = s_done.lock().unwrap();
                            s.active = Some(exact.path.clone());
                            selection(&w, &mut s, &exact);
                            w.set_photo_title(
                                exact
                                    .path
                                    .file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                                    .as_ref()
                                    .into(),
                            );
                            w.set_photo_revision(w.get_photo_revision().wrapping_add(1));
                            viewer_done.open(&w, &exact, vec![], w.get_full_quality());
                            w.invoke_focus_viewer();
                        }
                    }
                    if !remaining.is_empty() {
                        remaining.reverse();
                        undo_done.borrow_mut().push(UndoAction::Trash(remaining));
                        notice(
                            &w,
                            Err(first_error
                                .unwrap_or_else(|| "Could not restore all files".into())),
                        );
                    } else {
                        let count = restored_count.max(1);
                        notice(
                            &w,
                            Ok(if count == 1 {
                                "Restored from trash".into()
                            } else {
                                format!("Restored {count} files from trash")
                            }),
                        );
                    }
                });
                return;
            }
            if action == "trash" {
                let in_viewer = w.get_viewer_open();
                if !in_viewer && s.lock().unwrap().selection.active {
                    return;
                }
                let Some(entry) = entry else { return };
                let prev_index = {
                    let st = s.lock().unwrap();
                    if in_viewer {
                        st.selected
                            .or_else(|| st.positions.get(&entry.path).copied())
                            .or_else(|| usize::try_from(w.get_library_selection()).ok())
                    } else {
                        usize::try_from(w.get_library_selection()).ok()
                    }
                };
                if in_viewer {
                    trash_from_viewer(
                        &w,
                        &s,
                        &undo,
                        &busy,
                        &suppressor,
                        &viewer,
                        player.as_deref(),
                        entry,
                        prev_index,
                    );
                } else {
                    trash_entry(&w, &s, &undo, &busy, &suppressor, entry, prev_index);
                }
                return;
            }
            if action == "move-rejected" {
                let files = {
                    let s = s.lock().unwrap();
                    s.all
                        .iter()
                        .filter(|e| s.edits.get(&e.path).is_some_and(|x| x.rejected))
                        .map(|e| e.path.clone())
                        .collect::<Vec<_>>()
                };
                if files.is_empty() {
                    notice(&w, Ok("No rejected files".into()));
                    return;
                }
                let prev_index = usize::try_from(w.get_library_selection()).ok();
                busy.set(true);
                let weak = w.as_weak();
                let s = s.clone();
                let busy = busy.clone();
                let suppressor = suppressor.clone();
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let Some(folder) = rfd::FileDialog::new()
                        .set_title(format!("Move {} rejected files to folder", files.len()))
                        .pick_folder()
                    else {
                        let _ = tx.send((Vec::new(), Ok("Move cancelled".into())));
                        return;
                    };
                    let mut moved_paths = Vec::new();
                    let mut errors = Vec::new();
                    for source in files {
                        let mut suppressed = vec![source.clone()];
                        if let Some(name) = source.file_name() {
                            suppressed.push(folder.join(name));
                        }
                        let _guard =
                            SuppressGuard::new(suppressor.clone(), suppressed, WATCH_SUPPRESS_TTL);
                        match file_actions::move_file(&source, &folder) {
                            Ok(target) => {
                                let target = crate::paths::canonicalize(&target).unwrap_or(target);
                                catalog::migrate_ibis_records(&source, &target, false);
                                moved_paths.push((source, target));
                            }
                            Err(e) => errors.push(format!("{}: {e}", source.display())),
                        }
                    }
                    let moved = moved_paths.len();
                    let _ = tx.send((
                        moved_paths,
                        Ok(format!(
                            "Moved {moved} files{}",
                            if errors.is_empty() {
                                String::new()
                            } else {
                                format!(" · {} failures: {}", errors.len(), errors.join("; "))
                            }
                        )),
                    ));
                });
                crate::app::poll_channel_25ms(weak, rx, move |w, (moved_paths, result)| {
                    busy.set(false);
                    if !moved_paths.is_empty() {
                        let current_folder = PathBuf::from(w.get_folder().as_str());
                        let mut s = s.lock().unwrap();
                        if apply_moved_paths_in_state(&mut s, &current_folder, &moved_paths) {
                            refresh_filter_options(&w, &mut s);
                            project_with_selection(&w, &mut s, None, prev_index);
                        }
                    }
                    notice(&w, result);
                });
            }
        });
    }
}

fn rating_or_cull_affects_view(s: &State) -> bool {
    s.filter.rating > 0
        || s.filter.rating_mode == 2
        || s.filter.rejected_mode != 0
        || matches!(s.sort_column, sorting::Column::Rating)
}

fn edit(
    w: &AppWindow,
    state: &Arc<Mutex<State>>,
    suppressor: &Arc<Mutex<WatcherSuppressor>>,
    target: Option<PathBuf>,
    metadata_change: bool,
    change: impl FnOnce(&mut Edit),
) {
    let mut s = state.lock().unwrap();
    if s.metadata_busy {
        notice(
            w,
            Err("Wait for the current file operation to finish".into()),
        );
        return;
    }
    let Some(path) = target.or_else(|| s.active.clone()) else {
        return;
    };
    let old = s.edits.get(&path).cloned().unwrap_or_default();
    let mut edited = old.clone();
    change(&mut edited);
    if metadata_change && s.settings.write_metadata {
        if edited.rating != old.rating {
            edited.rejected = false;
        }
        if edited.rejected {
            edited.rating = 0;
        }
        let value = if edited.rejected { -1 } else { edited.rating };
        s.metadata_busy = true;
        w.set_edit_busy(true);
        let (tx, rx) = std::sync::mpsc::channel();
        let file = path.clone();
        let guard = SuppressGuard::new(
            suppressor.clone(),
            vec![file.clone(), exiftool_temp_path(&file)],
            WATCH_SUPPRESS_TTL,
        );
        std::thread::spawn(move || {
            let _guard = guard;
            let _ = tx.send(crate::media::metadata::write_rating(&file, value));
        });
        let state = state.clone();
        crate::app::poll_channel_25ms(w.as_weak(), rx, move |w, result| {
            let mut s = state.lock().unwrap();
            s.metadata_busy = false;
            w.set_edit_busy(false);
            match result {
                Ok(()) => {
                    super::catalog_db::invalidate_scan_cache(&path);
                    let live_meta = std::fs::metadata(&path).ok();
                    let live_size = live_meta.as_ref().map(|m| m.len());
                    let live_mtime = live_meta.as_ref().and_then(crate::media::mtime_nanos);
                    s.metadata_epoch += 1;
                    let epoch = s.metadata_epoch;
                    s.metadata_writes.insert(path.clone(), (epoch, value));
                    for entry in &mut s.all {
                        if entry.path == path {
                            let meta = Arc::make_mut(&mut entry.metadata);
                            meta["Rating"] = serde_json::json!(value);
                            meta["XMP-xmp:Rating"] = serde_json::json!(value);
                            if live_size.is_some() {
                                entry.file_size = live_size;
                            }
                            if live_mtime.is_some() {
                                entry.mtime_ns = live_mtime;
                            }
                        }
                    }
                    for entry in &mut s.entries {
                        if entry.path == path {
                            let meta = Arc::make_mut(&mut entry.metadata);
                            meta["Rating"] = serde_json::json!(value);
                            meta["XMP-xmp:Rating"] = serde_json::json!(value);
                            if live_size.is_some() {
                                entry.file_size = live_size;
                            }
                            if live_mtime.is_some() {
                                entry.mtime_ns = live_mtime;
                            }
                        }
                    }
                    if s.all.iter().any(|e| e.path == path) {
                        let prev_index = s.positions.get(&path).copied();
                        s.edits.insert(path.clone(), edited.clone());
                        if w.get_viewer_open() && rating_or_cull_affects_view(&s) {
                            s.library_dirty = true;
                        }
                        if !w.get_viewer_open() && rating_or_cull_affects_view(&s) {
                            project_with_selection(&w, &mut s, Some(path.clone()), prev_index);
                        } else {
                            update_row(&w, &s, &path);
                        }
                    }
                    if s.active.as_ref() == Some(&path) {
                        w.set_rating(edited.rating);
                        w.set_rejected(edited.rejected);
                    }
                    notice(&w, Ok("Saved to file metadata".into()));
                }
                Err(error) => notice(&w, Err(error)),
            }
        });
    } else {
        let result = if metadata_change {
            edited.save(&path)
        } else {
            edited.save_rotation(&path)
        };
        if let Err(error) = result {
            notice(w, Err(error));
            return;
        }
        if s.active.as_ref() == Some(&path) {
            w.set_rating(edited.rating);
            w.set_rejected(edited.rejected);
            w.set_rotation(edited.rotation);
            if !metadata_change && w.get_is_video() {
                w.invoke_video_rotate(edited.rotation);
            }
        }
        let prev_index = s.positions.get(&path).copied();
        s.edit_epoch += 1;
        let epoch = s.edit_epoch;
        s.edited_paths.insert(path.clone(), epoch);
        s.edits.insert(path.clone(), edited);
        if w.get_viewer_open() && metadata_change && rating_or_cull_affects_view(&s) {
            s.library_dirty = true;
        }
        if !w.get_viewer_open() && metadata_change && rating_or_cull_affects_view(&s) {
            project_with_selection(w, &mut s, Some(path), prev_index);
        } else {
            update_row(w, &s, &path);
        }
    }
}

pub(crate) fn notice(w: &AppWindow, result: Result<String, String>) {
    let message = match result {
        Ok(s) => s,
        Err(e) => format!("Could not complete action: {e}"),
    };
    let id = w.get_notice_id().wrapping_add(1);
    w.set_notice_id(id);
    w.set_action_status(message.into());
    let weak = w.as_weak();
    slint::Timer::single_shot(Duration::from_secs(4), move || {
        if let Some(w) = weak.upgrade()
            && w.get_notice_id() == id
        {
            w.set_action_status("".into());
        }
    });
}

fn copy_text_to_clipboard(
    clipboard: &Rc<RefCell<Option<arboard::Clipboard>>>,
    text: &str,
) -> Result<(), String> {
    let mut cb = clipboard.borrow_mut();
    if cb.is_none() {
        *cb = Some(arboard::Clipboard::new().map_err(|e| e.to_string())?);
    }
    cb.as_mut()
        .unwrap()
        .set_text(text)
        .map_err(|e| e.to_string())
}

fn copy_image_to_clipboard_async(
    w: &AppWindow,
    clipboard: &Rc<RefCell<Option<arboard::Clipboard>>>,
    rotation: i32,
) {
    let Some(pixels) = w.get_photo().to_rgba8() else {
        notice(w, Err("Image is still loading".into()));
        return;
    };
    let width = pixels.width();
    let height = pixels.height();
    let raw = pixels.as_bytes().to_vec();
    if rotation.rem_euclid(4) == 0 {
        let result = (|| -> Result<(), String> {
            let mut cb = clipboard.borrow_mut();
            if cb.is_none() {
                *cb = Some(arboard::Clipboard::new().map_err(|e| e.to_string())?);
            }
            cb.as_mut()
                .unwrap()
                .set_image(arboard::ImageData {
                    width: width as usize,
                    height: height as usize,
                    bytes: std::borrow::Cow::Owned(raw),
                })
                .map_err(|e| e.to_string())
        })();
        notice(w, result.map(|_| "Copied image".to_string()));
        return;
    }
    let weak = w.as_weak();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let res = image::RgbaImage::from_raw(width, height, raw)
            .ok_or_else(|| "Invalid image".to_string())
            .map(|im| {
                let rotated = match rotation.rem_euclid(4) {
                    1 => image::imageops::rotate90(&im),
                    2 => image::imageops::rotate180(&im),
                    3 => image::imageops::rotate270(&im),
                    _ => im,
                };
                (
                    rotated.width() as usize,
                    rotated.height() as usize,
                    rotated.into_raw(),
                )
            });
        let _ = tx.send(res);
    });
    let clipboard = clipboard.clone();
    crate::app::poll_channel_25ms(weak, rx, move |w, res| {
        let out = res.and_then(|(w_px, h_px, bytes)| {
            let mut cb = clipboard.borrow_mut();
            if cb.is_none() {
                *cb = Some(arboard::Clipboard::new().map_err(|e| e.to_string())?);
            }
            cb.as_mut()
                .unwrap()
                .set_image(arboard::ImageData {
                    width: w_px,
                    height: h_px,
                    bytes: std::borrow::Cow::Owned(bytes),
                })
                .map_err(|e| e.to_string())
        });
        notice(&w, out.map(|_| "Copied image".to_string()));
    });
}

fn next_viewer_index_after_trash(
    old_entries: &[PathBuf],
    old_index: Option<usize>,
    new_entries: &[PathBuf],
    fallback_index: Option<usize>,
) -> Option<usize> {
    if new_entries.is_empty() {
        return None;
    }
    if let Some(idx) = old_index {
        let positions: std::collections::HashMap<&std::path::Path, usize> = new_entries
            .iter()
            .enumerate()
            .map(|(i, p)| (p.as_path(), i))
            .collect();
        for path in old_entries.iter().skip(idx.saturating_add(1)) {
            if let Some(&new_idx) = positions.get(path.as_path()) {
                return Some(new_idx);
            }
        }
        for path in old_entries.iter().take(idx).rev() {
            if let Some(&new_idx) = positions.get(path.as_path()) {
                return Some(new_idx);
            }
        }
    }
    Some(fallback_index.unwrap_or(0).min(new_entries.len() - 1))
}

struct ViewerTrashContext {
    target_path: PathBuf,
    old_entries: Vec<PathBuf>,
    old_index: Option<usize>,
    viewer: Rc<viewer::Viewer>,
    stop_ack: Option<std::sync::mpsc::Receiver<()>>,
}

/// Revalidate affected duplicate group keepers before single-file Trash (context menu,
/// library Delete key, or viewer Trash) so removing a duplicate never proceeds if its
/// unselected keeper vanished or changed externally.
fn validate_single_duplicate_trash(
    w: &AppWindow,
    state: &Arc<Mutex<State>>,
    path: &std::path::Path,
) -> bool {
    let changed_count = {
        let mut s = state.lock().unwrap();
        if !s.duplicate_mode {
            return true;
        }
        let target = vec![path.to_path_buf()];
        let State {
            ref all,
            ref mut duplicate_report,
            ref mut duplicate_similar_index,
            ..
        } = *s;
        let count = if let Some(report) = duplicate_report {
            let changed = report.find_changed_paths_in_affected_groups(&target);
            if !changed.is_empty() {
                let existing: std::collections::HashSet<&std::path::Path> =
                    all.iter().map(|e| e.path.as_path()).collect();
                report.prune_stale_or_removed(&existing);
                if let Some(idx) = duplicate_similar_index {
                    idx.invalidate_stale(&existing);
                }
                changed.len()
            } else {
                0
            }
        } else {
            0
        };
        if count > 0 {
            crate::app::duplicates::ui::refresh_empty_hint(&mut s);
            project_with_selection(w, &mut s, None, None);
        }
        count
    };
    if changed_count > 0 {
        notice(
            w,
            Err(format!(
                "{changed_count} {} changed since duplicate scan — review updated groups before trashing",
                if changed_count == 1 { "file" } else { "files" }
            )),
        );
        return false;
    }
    true
}

fn trash_entry(
    w: &AppWindow,
    s: &Arc<Mutex<State>>,
    undo: &Rc<RefCell<Vec<UndoAction>>>,
    busy: &Rc<std::cell::Cell<bool>>,
    suppressor: &Arc<Mutex<WatcherSuppressor>>,
    entry: ImageEntry,
    prev_index: Option<usize>,
) {
    if !validate_single_duplicate_trash(w, s, &entry.path) {
        return;
    }
    trash_entries(w, s, undo, busy, suppressor, vec![entry], prev_index);
}

#[allow(clippy::too_many_arguments)]
fn trash_from_viewer(
    w: &AppWindow,
    s: &Arc<Mutex<State>>,
    undo: &Rc<RefCell<Vec<UndoAction>>>,
    busy: &Rc<std::cell::Cell<bool>>,
    suppressor: &Arc<Mutex<WatcherSuppressor>>,
    viewer: &Rc<viewer::Viewer>,
    player: Option<&video::Player>,
    entry: ImageEntry,
    prev_index: Option<usize>,
) {
    if !validate_single_duplicate_trash(w, s, &entry.path) {
        return;
    }
    // Stop playback and decoding to release open file handles (especially on Windows)
    // without closing the viewer back to the gallery.
    viewer.cancel();
    let stop_ack = if entry.video || w.get_is_video() {
        player.map(video::Player::stop_with_ack)
    } else {
        if let Some(player) = player {
            player.stop();
        }
        None
    };
    let old_entries: Vec<PathBuf> = s
        .lock()
        .unwrap()
        .entries
        .iter()
        .map(|e| e.path.clone())
        .collect();
    let viewer_ctx = ViewerTrashContext {
        target_path: entry.path.clone(),
        old_entries,
        old_index: prev_index,
        viewer: viewer.clone(),
        stop_ack,
    };
    trash_entries_inner(
        w,
        s,
        undo,
        busy,
        suppressor,
        vec![entry],
        prev_index,
        Some(viewer_ctx),
    );
}

pub(super) fn trash_entries(
    w: &AppWindow,
    s: &Arc<Mutex<State>>,
    undo: &Rc<RefCell<Vec<UndoAction>>>,
    busy: &Rc<std::cell::Cell<bool>>,
    suppressor: &Arc<Mutex<WatcherSuppressor>>,
    entries: Vec<ImageEntry>,
    prev_index: Option<usize>,
) {
    trash_entries_inner(w, s, undo, busy, suppressor, entries, prev_index, None);
}

#[allow(clippy::too_many_arguments)]
fn trash_entries_inner(
    w: &AppWindow,
    s: &Arc<Mutex<State>>,
    undo: &Rc<RefCell<Vec<UndoAction>>>,
    busy: &Rc<std::cell::Cell<bool>>,
    suppressor: &Arc<Mutex<WatcherSuppressor>>,
    entries: Vec<ImageEntry>,
    prev_index: Option<usize>,
    mut viewer_ctx: Option<ViewerTrashContext>,
) {
    if entries.is_empty() {
        return;
    }
    w.set_slideshow(false);
    if viewer_ctx.is_none() && w.get_viewer_open() {
        w.invoke_close_photo();
    }
    let stop_ack = viewer_ctx.as_mut().and_then(|ctx| ctx.stop_ack.take());
    let current_folder = PathBuf::from(w.get_folder().as_str());
    let items_with_edits: Vec<(ImageEntry, Option<Edit>)> = {
        let s = s.lock().unwrap();
        entries
            .into_iter()
            .map(|entry| {
                let edit = s.edits.get(&entry.path).cloned();
                (entry, edit)
            })
            .collect()
    };
    let all_paths: Vec<PathBuf> = items_with_edits
        .iter()
        .map(|(e, _)| e.path.clone())
        .collect();
    busy.set(true);
    let weak = w.as_weak();
    let s = s.clone();
    let undo = undo.clone();
    let busy = busy.clone();
    let guard = SuppressGuard::new(suppressor.clone(), all_paths, WATCH_SUPPRESS_TTL);
    let retry_open_handles = viewer_ctx.is_some();
    // The filesystem work runs off the UI thread; its result owns the undo records.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _guard = guard;
        if let Some(ack) = stop_ack {
            let _ = ack.recv_timeout(Duration::from_secs(2));
        }
        let mut trashed = Vec::new();
        let mut vanished = Vec::new();
        let mut errors = Vec::new();
        if !retry_open_handles && items_with_edits.len() > 1 {
            let paths: Vec<PathBuf> = items_with_edits
                .iter()
                .map(|(entry, _)| entry.path.clone())
                .collect();
            let results = file_actions::trash_files(&paths);
            for ((entry, edit), (_, result)) in items_with_edits.into_iter().zip(results) {
                match result {
                    Ok(items) => trashed.push(TrashUndoEntry {
                        items,
                        entry,
                        edit,
                        folder: current_folder.clone(),
                    }),
                    Err(err) => {
                        if !entry.path.exists() {
                            vanished.push(entry.path);
                        }
                        errors.push(err);
                    }
                }
            }
        } else {
            for (entry, edit) in items_with_edits {
                let mut result = file_actions::trash_file(&entry.path);
                if retry_open_handles && result.is_err() && entry.path.exists() {
                    // Allow any cancelled photo/video worker a brief window to close its file handle.
                    for _ in 0..3 {
                        std::thread::sleep(Duration::from_millis(50));
                        if !entry.path.exists() {
                            break;
                        }
                        result = file_actions::trash_file(&entry.path);
                        if result.is_ok() {
                            break;
                        }
                    }
                }
                match result {
                    Ok(items) => trashed.push(TrashUndoEntry {
                        items,
                        entry,
                        edit,
                        folder: current_folder.clone(),
                    }),
                    Err(err) => {
                        if !entry.path.exists() {
                            vanished.push(entry.path);
                        }
                        errors.push(err);
                    }
                }
            }
        }
        let _ = tx.send((trashed, vanished, errors));
    });
    enum ViewerPostTrash {
        OpenIndex(usize),
        ReloadPhoto(ImageEntry),
        Close,
    }
    crate::app::poll_channel_25ms(weak, rx, move |w, (trashed, vanished, errors)| {
        busy.set(false);
        let mut removed_paths: Vec<PathBuf> =
            trashed.iter().map(|item| item.entry.path.clone()).collect();
        removed_paths.extend(vanished);
        let trashed_count = trashed.len();
        if !trashed.is_empty() {
            undo.borrow_mut().push(UndoAction::Trash(trashed));
        }
        let mut viewer_for_reload = None;
        let viewer_action = if let Some(ctx) = viewer_ctx {
            let mut s = s.lock().unwrap();
            let still_on_target = s.active.as_ref() == Some(&ctx.target_path);
            let removed_any = !removed_paths.is_empty();
            if removed_any && remove_paths_from_state(&mut s, &removed_paths) {
                refresh_filter_options(&w, &mut s);
                let preferred = if w.get_viewer_open() && !still_on_target {
                    s.active.clone()
                } else {
                    None
                };
                project_with_selection(&w, &mut s, preferred, prev_index);
            }
            if w.get_viewer_open() && !w.get_viewer_from_import() && still_on_target {
                if removed_any {
                    let new_paths: Vec<PathBuf> =
                        s.entries.iter().map(|e| e.path.clone()).collect();
                    match next_viewer_index_after_trash(
                        &ctx.old_entries,
                        ctx.old_index,
                        &new_paths,
                        prev_index,
                    ) {
                        Some(idx) => Some(ViewerPostTrash::OpenIndex(idx)),
                        None => Some(ViewerPostTrash::Close),
                    }
                } else if w.get_is_video() {
                    s.selected.map(ViewerPostTrash::OpenIndex)
                } else if w.get_photo_loading() {
                    viewer_for_reload = Some(ctx.viewer);
                    s.all
                        .iter()
                        .find(|e| e.path == ctx.target_path)
                        .cloned()
                        .map(ViewerPostTrash::ReloadPhoto)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            if !removed_paths.is_empty() {
                let mut s = s.lock().unwrap();
                if remove_paths_from_state(&mut s, &removed_paths) {
                    refresh_filter_options(&w, &mut s);
                    project_with_selection(&w, &mut s, None, prev_index);
                }
            }
            None
        };
        if let Some(action) = viewer_action {
            match action {
                ViewerPostTrash::OpenIndex(idx) => w.invoke_open_photo(idx as i32),
                ViewerPostTrash::ReloadPhoto(entry) => {
                    if let Some(viewer) = viewer_for_reload {
                        viewer.open(&w, &entry, vec![], w.get_full_quality());
                    }
                }
                ViewerPostTrash::Close => w.invoke_close_photo(),
            }
        }
        let shortcut = if cfg!(target_os = "macos") {
            "⌘Z"
        } else {
            "Ctrl+Z"
        };
        if trashed_count > 0 && errors.is_empty() {
            let msg = if trashed_count == 1 {
                format!("Moved to system trash · {shortcut} to undo")
            } else {
                format!("Moved {trashed_count} files to system trash · {shortcut} to undo")
            };
            notice(&w, Ok(msg));
        } else if trashed_count > 0 {
            notice(
                &w,
                Ok(format!(
                    "Moved {trashed_count} files to trash · {} failed ({})",
                    errors.len(),
                    errors[0]
                )),
            );
        } else if let Some(first_err) = errors.into_iter().next() {
            notice(&w, Err(first_err));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::next_viewer_index_after_trash;
    use std::path::PathBuf;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn viewer_trash_advances_to_next_item_clamps_at_end_and_closes_when_empty() {
        let old = paths(&["a", "b", "c", "d"]);
        // Middle item removed: advances to "c" (index 1)
        assert_eq!(
            next_viewer_index_after_trash(&old, Some(1), &paths(&["a", "c", "d"]), Some(1)),
            Some(1)
        );
        // First item removed: advances to "b" (index 0)
        assert_eq!(
            next_viewer_index_after_trash(&old, Some(0), &paths(&["b", "c", "d"]), Some(0)),
            Some(0)
        );
        // Last item removed: falls back to previous surviving item "c" (index 2)
        assert_eq!(
            next_viewer_index_after_trash(&old, Some(3), &paths(&["a", "b", "c"]), Some(3)),
            Some(2)
        );
        // Duplicate mode: groups [a, b] and [c, d]; trashing "b" also prunes singleton "a" -> [c, d].
        // Must open "c" (index 0), not skip to "d" (index 1).
        assert_eq!(
            next_viewer_index_after_trash(&old, Some(1), &paths(&["c", "d"]), Some(1)),
            Some(0)
        );
        // Duplicate mode at end: trashing "d" also prunes singleton "c" -> [a, b].
        // Must fall back to nearest surviving predecessor "b" (index 1).
        assert_eq!(
            next_viewer_index_after_trash(&old, Some(3), &paths(&["a", "b"]), Some(3)),
            Some(1)
        );
        // Only item removed: returns None so viewer closes back to gallery
        assert_eq!(
            next_viewer_index_after_trash(&paths(&["a"]), Some(0), &[], Some(0)),
            None
        );
        // Unknown previous index falls back to first remaining item
        assert_eq!(
            next_viewer_index_after_trash(&[], None, &paths(&["x", "y"]), None),
            Some(0)
        );
    }
}
