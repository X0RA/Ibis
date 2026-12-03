use super as organize;
use crate::app::{
    AppWindow, OrganizeRecentFolder, State, duplicates, file_actions,
    library::{
        LibraryCtx,
        actions::notice,
        catalog::Edit,
        filter::refresh_filter_options,
        projection::project_with_selection,
        scan::start_scan,
        watcher::{SuppressGuard, UndoAction, WATCH_SUPPRESS_TTL},
    },
    state::{apply_moved_paths_in_state, remove_paths_from_state, restore_entries_in_state},
};
use crate::media::ImageEntry;
use slint::{ComponentHandle, VecModel};
use std::{
    cell::RefCell,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

const MAX_RECENT_DESTINATIONS: usize = 6;

pub(crate) struct OrganizeRuntime {
    snapshot_paths: Vec<PathBuf>,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    conflict_gate: Arc<organize::OrganizeConflictGate>,
    last_summary_dest: Option<PathBuf>,
    recent_destinations: Vec<PathBuf>,
}

impl Default for OrganizeRuntime {
    fn default() -> Self {
        Self {
            snapshot_paths: Vec::new(),
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            conflict_gate: organize::OrganizeConflictGate::new(),
            last_summary_dest: None,
            recent_destinations: Vec::new(),
        }
    }
}

fn record_recent_destination(recent: &mut Vec<PathBuf>, dir: PathBuf) {
    if dir.as_os_str().is_empty() {
        return;
    }
    recent.retain(|p| p != &dir);
    recent.insert(0, dir);
    recent.truncate(MAX_RECENT_DESTINATIONS);
}

fn recent_destination_labels(paths: &[PathBuf]) -> Vec<(String, String)> {
    let mut base_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let bases: Vec<String> = paths
        .iter()
        .map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| p.to_string_lossy().into_owned())
        })
        .collect();
    for base in &bases {
        *base_counts.entry(base.to_lowercase()).or_default() += 1;
    }

    let mut parent_labels = Vec::with_capacity(paths.len());
    let mut parent_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for (path, base) in paths.iter().zip(&bases) {
        let label = if base_counts.get(&base.to_lowercase()).copied().unwrap_or(0) > 1
            && let Some(parent) = path
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
        {
            format!("{parent}/{base}")
        } else {
            base.clone()
        };
        *parent_counts.entry(label.to_lowercase()).or_default() += 1;
        parent_labels.push(label);
    }

    paths
        .iter()
        .zip(parent_labels)
        .map(|(path, label)| {
            let full = path.to_string_lossy().into_owned();
            let final_label = if parent_counts
                .get(&label.to_lowercase())
                .copied()
                .unwrap_or(0)
                > 1
            {
                full.clone()
            } else {
                label
            };
            (full, final_label)
        })
        .collect()
}

fn sync_recent_destinations(w: &AppWindow, recent: &[PathBuf]) {
    let items: Vec<OrganizeRecentFolder> = recent_destination_labels(recent)
        .into_iter()
        .map(|(path, label)| OrganizeRecentFolder {
            path: path.into(),
            label: label.into(),
        })
        .collect();
    w.set_organize_recent_destinations(Rc::new(VecModel::from(items)).into());
}

fn read_organize_config(w: &AppWindow) -> organize::OrganizeConfig {
    organize::OrganizeConfig {
        action: organize::OrganizeAction::from_index(w.get_organize_action_mode()),
        destination: PathBuf::from(w.get_organize_destination().as_str()),
        primary: organize::OrganizeAxis::from_index(w.get_organize_primary_axis()),
        secondary: organize::OrganizeAxis::from_index(w.get_organize_secondary_axis()),
        date_format: organize::DateFormat::from_index(w.get_organize_date_format()),
        include_pairs: w.get_organize_include_pairs(),
        collision: organize::CollisionPolicy::from_index(w.get_organize_collision_policy()),
        remove_empty_dirs: w.get_organize_remove_empty_dirs(),
        source_root: PathBuf::from(w.get_folder().as_str()),
    }
}

fn build_organize_plan(
    s: &State,
    snapshot_paths: &[PathBuf],
    config: &organize::OrganizeConfig,
) -> Vec<organize::PlannedItem> {
    let entry_map: std::collections::HashMap<&std::path::Path, &ImageEntry> =
        s.all.iter().map(|e| (e.path.as_path(), e)).collect();
    let selected_items: Vec<(&ImageEntry, Edit)> = snapshot_paths
        .iter()
        .filter_map(|p| {
            entry_map
                .get(p.as_path())
                .map(|&e| (e, s.edits.get(p).cloned().unwrap_or_default()))
        })
        .collect();
    organize::plan_items(&selected_items, &s.pairs, &s.all, &s.edits, config)
}

fn refresh_organize_preview(w: &AppWindow, state: &Arc<Mutex<State>>, snapshot_paths: &[PathBuf]) {
    let config = read_organize_config(w);
    let preview = {
        let s = state.lock().unwrap();
        let plan = build_organize_plan(&s, snapshot_paths, &config);
        organize::preview_from_plan(&plan, &config.destination)
    };
    w.set_organize_preview_summary(organize::format_preview_summary(&preview).into());
    let examples: Vec<slint::SharedString> = preview
        .examples
        .into_iter()
        .map(slint::SharedString::from)
        .collect();
    w.set_organize_preview_examples(Rc::new(VecModel::from(examples)).into());
}

fn poll_organize_events(
    weak: slint::Weak<AppWindow>,
    rx: std::sync::mpsc::Receiver<organize::OrganizeEvent>,
    state: Arc<Mutex<State>>,
    undo: Rc<RefCell<Vec<UndoAction>>>,
    busy: Rc<std::cell::Cell<bool>>,
    run_id: u64,
) {
    slint::Timer::single_shot(Duration::from_millis(40), move || {
        let Some(w) = weak.upgrade() else { return };
        let mut finished = false;
        while let Ok(event) = rx.try_recv() {
            let is_current = state.lock().unwrap().organize_run_id == run_id;
            match event {
                organize::OrganizeEvent::Progress {
                    completed,
                    total,
                    current_name,
                } => {
                    if !is_current {
                        continue;
                    }
                    w.set_organize_completed(completed as i32);
                    w.set_organize_total(total as i32);
                    w.set_organize_current_name(current_name.into());
                    w.set_organize_progress(if total > 0 {
                        (completed as f32 / total as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    });
                }
                organize::OrganizeEvent::Conflict(prompt) => {
                    if !is_current {
                        continue;
                    }
                    w.set_organize_conflict_file_name(prompt.file_name.into());
                    w.set_organize_conflict_target_path(prompt.target_path.into());
                    w.set_organize_conflict_renamed_name(prompt.renamed_name.into());
                    w.set_organize_conflict_sizes(
                        format!(
                            "Existing: {} · Incoming: {}",
                            duplicates::format_bytes(prompt.existing_size),
                            duplicates::format_bytes(prompt.incoming_size)
                        )
                        .into(),
                    );
                    w.set_organize_conflict_remaining(prompt.remaining_count as i32);
                    w.set_organize_conflict_remember(false);
                    w.set_organize_phase(3);
                }
                organize::OrganizeEvent::Done(summary) => {
                    finished = true;
                    {
                        let mut st = state.lock().unwrap();
                        if st.organize_run_id == run_id {
                            st.organize_cancel = None;
                            st.organize_conflict_gate = None;
                            busy.set(false);
                        } else if st.organize_cancel.is_none() {
                            busy.set(false);
                        }
                    }
                    let is_copy = summary.action == organize::OrganizeAction::Copy;
                    let current_folder = PathBuf::from(w.get_folder().as_str());
                    let mut rescan_current = false;
                    if let Some(ref rec) = summary.undo
                        && !rec.items.is_empty()
                    {
                        if is_current && !is_copy {
                            let moved_pairs: Vec<(PathBuf, PathBuf)> = rec
                                .items
                                .iter()
                                .map(|item| (item.source.clone(), item.target.clone()))
                                .collect();
                            let mut s = state.lock().unwrap();
                            if apply_moved_paths_in_state(&mut s, &current_folder, &moved_pairs) {
                                refresh_filter_options(&w, &mut s);
                                project_with_selection(&w, &mut s, None, None);
                            }
                        } else if is_current && is_copy && !current_folder.as_os_str().is_empty() {
                            let s = state.lock().unwrap();
                            let copied_inside = rec.items.iter().any(|item| {
                                if s.recursive {
                                    item.target.starts_with(&current_folder)
                                } else {
                                    item.target.parent() == Some(current_folder.as_path())
                                }
                            });
                            if copied_inside {
                                rescan_current = true;
                            }
                        }
                    }
                    if let Some(rec) = summary.undo
                        && !rec.items.is_empty()
                    {
                        undo.borrow_mut().push(UndoAction::Organize(rec));
                    }
                    if !is_current {
                        continue;
                    }
                    let title = if summary.cancelled {
                        if is_copy {
                            "Copy cancelled"
                        } else {
                            "Move cancelled"
                        }
                    } else if is_copy {
                        "Copy complete"
                    } else {
                        "Move complete"
                    };
                    let verb = if is_copy { "copied" } else { "moved" };
                    let mut detail = format!(
                        "{} {} {verb}",
                        summary.succeeded,
                        if summary.succeeded == 1 {
                            "file"
                        } else {
                            "files"
                        }
                    );
                    if summary.renamed > 0 {
                        detail.push_str(&format!(" ({} renamed)", summary.renamed));
                    }
                    if summary.skipped > 0 {
                        detail.push_str(&format!(" · {} skipped", summary.skipped));
                    }
                    if summary.failed > 0 {
                        detail.push_str(&format!(" · {} failed", summary.failed));
                    }
                    w.set_organize_summary_cancelled(summary.cancelled);
                    w.set_organize_summary_title(title.into());
                    w.set_organize_summary_detail(detail.into());
                    w.set_organize_summary_destination(
                        summary.destination.to_string_lossy().as_ref().into(),
                    );
                    w.set_organize_summary_error(summary.first_error.unwrap_or_default().into());
                    w.set_organize_phase(4);
                    if rescan_current && current_folder.is_dir() {
                        start_scan(&w, current_folder, state.clone());
                    }
                }
            }
        }
        if !finished {
            poll_organize_events(weak, rx, state, undo, busy, run_id);
        }
    });
}

pub(crate) fn wire(w: &AppWindow, ctx: &LibraryCtx) {
    let state = &ctx.state;
    let organize_rt = &ctx.organize_rt;
    let operation = &ctx.operation;
    let suppressor = &ctx.suppressor;
    let undo = &ctx.undo;
    // Batch Organize modal callbacks
    {
        let weak = w.as_weak();
        let s = state.clone();
        let org = organize_rt.clone();
        let busy = operation.clone();
        w.on_open_organize(move || {
            let Some(w) = weak.upgrade() else { return };
            if busy.get() || s.lock().unwrap().metadata_busy {
                w.set_action_status("File operation in progress…".into());
                return;
            }
            let (selected_paths, default_pairs) = {
                let s = s.lock().unwrap();
                let visible: Vec<PathBuf> = s.entries.iter().map(|e| e.path.clone()).collect();
                let ordered = s.selection.ordered_selected(&visible);
                (ordered, w.get_pair_files() && !s.duplicate_mode)
            };
            if selected_paths.is_empty() {
                return;
            }
            {
                let mut rt = org.borrow_mut();
                rt.snapshot_paths = selected_paths.clone();
                sync_recent_destinations(&w, &rt.recent_destinations);
            }
            w.set_organize_selected_count(selected_paths.len() as i32);
            w.set_organize_include_pairs(default_pairs);
            refresh_organize_preview(&w, &s, &selected_paths);
            w.set_organize_phase(1);
        });
    }
    {
        let weak = w.as_weak();
        let org = organize_rt.clone();
        w.on_organize_choose_destination(move || {
            let Some(w) = weak.upgrade() else { return };
            let weak_done = w.as_weak();
            let org_done = org.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(file_actions::choose_folder());
            });
            crate::app::poll_channel_25ms(weak_done, rx, move |w, picked| match picked {
                Ok(Some(dir)) => {
                    let dir = crate::paths::canonicalize(&dir).unwrap_or(dir);
                    {
                        let mut rt = org_done.borrow_mut();
                        record_recent_destination(&mut rt.recent_destinations, dir.clone());
                        sync_recent_destinations(&w, &rt.recent_destinations);
                    }
                    w.set_organize_destination(dir.to_string_lossy().as_ref().into());
                    w.invoke_organize_config_changed();
                }
                Ok(None) => {}
                Err(err) => notice(&w, Err(err)),
            });
        });
    }
    {
        let weak = w.as_weak();
        let org = organize_rt.clone();
        w.on_organize_select_destination(move |path| {
            let Some(w) = weak.upgrade() else { return };
            if path.is_empty() {
                return;
            }
            {
                let mut rt = org.borrow_mut();
                record_recent_destination(
                    &mut rt.recent_destinations,
                    PathBuf::from(path.as_str()),
                );
                sync_recent_destinations(&w, &rt.recent_destinations);
            }
            w.set_organize_destination(path);
            w.invoke_organize_config_changed();
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        let org = organize_rt.clone();
        w.on_organize_config_changed(move || {
            let Some(w) = weak.upgrade() else { return };
            let paths = org.borrow().snapshot_paths.clone();
            refresh_organize_preview(&w, &s, &paths);
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        let org = organize_rt.clone();
        let undo = undo.clone();
        let busy = operation.clone();
        let suppressor = suppressor.clone();
        w.on_organize_start(move || {
            let Some(w) = weak.upgrade() else { return };
            if busy.get() || s.lock().unwrap().metadata_busy {
                return;
            }
            let config = read_organize_config(&w);
            if config.destination.as_os_str().is_empty() {
                notice(&w, Err("Choose a destination folder first".into()));
                return;
            }
            let snapshot_paths = org.borrow().snapshot_paths.clone();
            let plan = {
                let s = s.lock().unwrap();
                build_organize_plan(&s, &snapshot_paths, &config)
            };
            if plan.is_empty() {
                w.set_organize_phase(0);
                return;
            }
            let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let gate = organize::OrganizeConflictGate::new();
            let run_id = {
                let mut st = s.lock().unwrap();
                st.organize_run_id = st.organize_run_id.wrapping_add(1);
                st.organize_cancel = Some(cancel.clone());
                st.organize_conflict_gate = Some(gate.clone());
                st.organize_run_id
            };
            {
                let mut rt = org.borrow_mut();
                rt.cancel = cancel.clone();
                rt.conflict_gate = gate.clone();
                rt.last_summary_dest = Some(config.destination.clone());
                record_recent_destination(&mut rt.recent_destinations, config.destination.clone());
                sync_recent_destinations(&w, &rt.recent_destinations);
            }
            busy.set(true);
            w.set_organize_completed(0);
            w.set_organize_total(plan.len() as i32);
            w.set_organize_current_name("".into());
            w.set_organize_progress(0.0);
            w.set_organize_phase(2);

            let (tx, rx) = std::sync::mpsc::channel::<organize::OrganizeEvent>();
            let worker_sup = suppressor.clone();
            let worker_config = config.clone();
            std::thread::spawn(move || {
                let cancel_ref = cancel.clone();
                let _ = organize::run_organize(
                    &plan,
                    &worker_config,
                    &gate,
                    move || cancel_ref.load(std::sync::atomic::Ordering::Relaxed),
                    move |ev| {
                        let _ = tx.send(ev);
                    },
                    move |paths| SuppressGuard::new(worker_sup.clone(), paths, WATCH_SUPPRESS_TTL),
                );
            });

            poll_organize_events(
                w.as_weak(),
                rx,
                s.clone(),
                undo.clone(),
                busy.clone(),
                run_id,
            );
        });
    }
    {
        let org = organize_rt.clone();
        w.on_organize_cancel(move || {
            let rt = org.borrow();
            rt.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            rt.conflict_gate.cancel();
        });
    }
    {
        let weak = w.as_weak();
        let org = organize_rt.clone();
        w.on_organize_resolve_conflict(move |rename, apply_to_all| {
            let action = if rename {
                organize::ConflictReplyAction::Rename
            } else {
                organize::ConflictReplyAction::Skip
            };
            org.borrow()
                .conflict_gate
                .respond(organize::OrganizeConflictReply {
                    action,
                    apply_to_all,
                });
            if let Some(w) = weak.upgrade() {
                w.set_organize_conflict_remember(false);
                w.set_organize_phase(2);
            }
        });
    }
    {
        let weak = w.as_weak();
        w.on_organize_close(move || {
            if let Some(w) = weak.upgrade() {
                w.set_organize_phase(0);
            }
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        let org = organize_rt.clone();
        w.on_organize_open_destination(move || {
            let Some(w) = weak.upgrade() else { return };
            w.set_organize_phase(0);
            if let Some(dest) = org.borrow().last_summary_dest.clone()
                && dest.is_dir()
            {
                start_scan(&w, dest, s.clone());
            }
        });
    }

    // Undo Move/Copy confirmation callbacks
    {
        let weak = w.as_weak();
        let s = state.clone();
        let undo = undo.clone();
        let busy = operation.clone();
        let suppressor = suppressor.clone();
        w.on_undo_organize_confirm(move || {
            let Some(w) = weak.upgrade() else { return };
            w.set_undo_confirm_open(false);
            if busy.get() || s.lock().unwrap().metadata_busy {
                w.set_action_status("File operation in progress…".into());
                return;
            }
            let record = {
                let mut stack = undo.borrow_mut();
                match stack.last() {
                    Some(UndoAction::Organize(_)) => match stack.pop() {
                        Some(UndoAction::Organize(rec)) => rec,
                        _ => return,
                    },
                    _ => return,
                }
            };
            busy.set(true);
            let is_copy = record.action == organize::OrganizeAction::Copy;
            let weak_done = w.as_weak();
            let s_done = s.clone();
            let undo_done = undo.clone();
            let busy_done = busy.clone();
            let sup_worker = suppressor.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let result = organize::undo_organize(&record, move |paths| {
                    SuppressGuard::new(sup_worker.clone(), paths, WATCH_SUPPRESS_TTL)
                });
                let _ = tx.send((record, result));
            });
            crate::app::poll_channel_25ms(weak_done, rx, move |w, (record, result)| {
                busy_done.set(false);
                if !result.remaining_items.is_empty() {
                    undo_done.borrow_mut().push(UndoAction::Organize(
                        organize::OrganizeUndoRecord {
                            action: record.action,
                            destination: record.destination.clone(),
                            items: result.remaining_items.clone(),
                            created_dirs: record.created_dirs.clone(),
                        },
                    ));
                }
                let current_folder = PathBuf::from(w.get_folder().as_str());
                {
                    let mut s = s_done.lock().unwrap();
                    let mut state_changed = false;
                    if is_copy {
                        if !result.removed_copies.is_empty()
                            && remove_paths_from_state(&mut s, &result.removed_copies)
                        {
                            state_changed = true;
                        }
                    } else if !result.moved_back.is_empty() {
                        // First update entries that were still inside the open folder
                        let mut restore_items = Vec::new();
                        let moved_set: std::collections::HashSet<&std::path::Path> = result
                            .moved_back
                            .iter()
                            .map(|(_, src)| src.as_path())
                            .collect();
                        if apply_moved_paths_in_state(&mut s, &current_folder, &result.moved_back) {
                            state_changed = true;
                        }
                        // Also restore entries that had moved outside current_folder and are now back inside
                        for item in &record.items {
                            if moved_set.contains(item.source.as_path()) {
                                let in_folder = !current_folder.as_os_str().is_empty()
                                    && if s.recursive {
                                        item.source.starts_with(&current_folder)
                                    } else {
                                        item.source.parent() == Some(current_folder.as_path())
                                    };
                                if in_folder && !s.all.iter().any(|e| e.path == item.source) {
                                    restore_items.push((item.entry.clone(), item.edit.clone()));
                                }
                            }
                        }
                        if !restore_items.is_empty() {
                            restore_entries_in_state(&mut s, restore_items);
                            state_changed = true;
                        }
                    }
                    if state_changed {
                        refresh_filter_options(&w, &mut s);
                        project_with_selection(&w, &mut s, None, None);
                    }
                }
                let verb = if is_copy {
                    "Removed copied"
                } else {
                    "Restored"
                };
                let mut msg = format!(
                    "{verb} {} {}",
                    result.restored,
                    if result.restored == 1 {
                        "file"
                    } else {
                        "files"
                    }
                );
                if result.skipped > 0 {
                    msg.push_str(&format!(" · {} skipped", result.skipped));
                }
                if result.failed > 0 {
                    msg.push_str(&format!(" · {} failed", result.failed));
                    if let Some(err) = result.first_error {
                        msg.push_str(&format!(" ({err})"));
                    }
                }
                notice(&w, Ok(msg));
            });
        });
    }
    {
        let weak = w.as_weak();
        w.on_undo_organize_cancel(move || {
            if let Some(w) = weak.upgrade() {
                w.set_undo_confirm_open(false);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_destinations_deduplicate_order_mru_and_cap() {
        let mut recent = Vec::new();
        record_recent_destination(&mut recent, PathBuf::new());
        assert!(recent.is_empty());

        for i in 1..=8 {
            record_recent_destination(&mut recent, PathBuf::from(format!("/dest/folder-{i}")));
        }
        assert_eq!(recent.len(), MAX_RECENT_DESTINATIONS);
        assert_eq!(recent[0], PathBuf::from("/dest/folder-8"));
        assert_eq!(recent[5], PathBuf::from("/dest/folder-3"));

        // Re-picking an older entry moves it back to front without duplicating
        record_recent_destination(&mut recent, PathBuf::from("/dest/folder-5"));
        assert_eq!(recent.len(), MAX_RECENT_DESTINATIONS);
        assert_eq!(recent[0], PathBuf::from("/dest/folder-5"));
        assert_eq!(
            recent
                .iter()
                .filter(|p| *p == &PathBuf::from("/dest/folder-5"))
                .count(),
            1
        );
    }

    #[test]
    fn recent_destination_labels_disambiguate_colliding_folder_names() {
        let paths = vec![
            PathBuf::from("/Photos/2026/Keep"),
            PathBuf::from("/Photos/2025/Keep"),
            PathBuf::from("/Photos/Archive"),
        ];
        let labels = recent_destination_labels(&paths);
        assert_eq!(
            labels,
            vec![
                ("/Photos/2026/Keep".into(), "2026/Keep".into()),
                ("/Photos/2025/Keep".into(), "2025/Keep".into()),
                ("/Photos/Archive".into(), "Archive".into()),
            ]
        );

        // Identical parent+leaf falls back to full path
        let deep = vec![PathBuf::from("/a/same/Keep"), PathBuf::from("/b/same/Keep")];
        let deep_labels = recent_destination_labels(&deep);
        assert_eq!(
            deep_labels,
            vec![
                ("/a/same/Keep".into(), "/a/same/Keep".into()),
                ("/b/same/Keep".into(), "/b/same/Keep".into()),
            ]
        );
    }
}
