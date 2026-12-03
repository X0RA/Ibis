use super as duplicates;
use crate::{
    app::{
        AppWindow, State,
        library::{
            LibraryCtx,
            actions::notice,
            projection::{project_with_selection, sync_selection_rows},
        },
    },
    media::ImageEntry,
};
use slint::ComponentHandle;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub(crate) fn exit_duplicate_mode_in_state(
    w: &AppWindow,
    s: &mut State,
    restore_group_and_pair: bool,
) {
    if !s.duplicate_mode {
        return;
    }
    s.duplicate_mode = false;
    s.duplicate_modal_phase = 0;
    s.duplicate_report = None;
    s.duplicate_similar_index = None;
    s.duplicate_empty_hint.clear();
    s.duplicate_frozen_selection = None;
    s.duplicate_frozen_filtered = None;
    s.duplicate_last_preset = None;
    s.pending_dup_trash_confirm = None;

    // Restore pre-scan selection (pruned to files that still exist in the catalog).
    if s.pre_dup_selection_active {
        let existing: HashSet<&Path> = s.all.iter().map(|e| e.path.as_path()).collect();
        let restored: HashSet<PathBuf> = s
            .pre_dup_selection_paths
            .drain()
            .filter(|p| existing.contains(p.as_path()))
            .collect();
        s.pre_dup_selection_active = false;
        if restored.is_empty() {
            s.selection.exit();
        } else {
            s.selection.enter();
            s.selection.set_selected(restored);
        }
    } else {
        s.pre_dup_selection_paths.clear();
        s.selection.exit();
    }

    w.set_duplicate_mode(false);
    w.set_duplicate_modal_phase(0);
    w.set_duplicate_trash_confirm_open(false);
    w.set_select_mode(s.selection.active);
    w.set_selected_count(s.selection.count() as i32);

    if restore_group_and_pair {
        w.set_group_mode(s.pre_dup_group_mode);
        w.set_pair_files(s.pre_dup_pair_files);
        s.filter.pair = s.pre_dup_pair_files;
        s.sort_column = s.pre_dup_sort_column;
        s.descending = s.pre_dup_descending;
        w.set_sort_column(s.sort_column.index());
        w.set_sort_descending(s.descending);
    }
}

/// Expand a set of paths with any paired RAW/JPEG partners when RAW+JPEG pairing is active.
fn expand_with_pairs(
    base_paths: impl IntoIterator<Item = PathBuf>,
    pairs: &HashMap<PathBuf, PathBuf>,
    all_set: &HashSet<&Path>,
    pair_active: bool,
) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in base_paths {
        if all_set.contains(p.as_path()) && seen.insert(p.clone()) {
            out.push(p.clone());
        }
        if pair_active
            && let Some(partner) = pairs.get(&p)
            && all_set.contains(partner.as_path())
            && seen.insert(partner.clone())
        {
            out.push(partner.clone());
        }
    }
    out
}

fn live_filtered_paths(s: &State) -> Vec<PathBuf> {
    let all_set: HashSet<&Path> = s.all.iter().map(|e| e.path.as_path()).collect();
    let matched: Vec<PathBuf> = s
        .all
        .iter()
        .filter(|e| {
            let edit = s.edits.get(&e.path).cloned().unwrap_or_default();
            s.filter.matches(e, &edit)
        })
        .map(|e| e.path.clone())
        .collect();
    expand_with_pairs(matched, &s.pairs, &all_set, s.filter.pair)
}

fn live_selection_paths(s: &State) -> Vec<PathBuf> {
    let all_set: HashSet<&Path> = s.all.iter().map(|e| e.path.as_path()).collect();
    if !s.selection.active || s.selection.selected.is_empty() {
        return Vec::new();
    }
    expand_with_pairs(
        s.selection.selected.iter().cloned(),
        &s.pairs,
        &all_set,
        s.filter.pair,
    )
}

fn prune_existing(paths: &[PathBuf], all_set: &HashSet<&Path>) -> Vec<PathBuf> {
    paths
        .iter()
        .filter(|p| all_set.contains(p.as_path()))
        .cloned()
        .collect()
}

struct DraftConfig {
    mode: duplicates::DuplicateModeKind,
    scope: duplicates::ScanScopeKind,
    similar: duplicates::SimilarOptions,
}

fn read_modal_draft(w: &AppWindow) -> DraftConfig {
    let mode = if w.get_duplicate_mode_kind() == 1 {
        duplicates::DuplicateModeKind::Similar
    } else {
        duplicates::DuplicateModeKind::Exact
    };
    let scope = match w.get_duplicate_scope_kind() {
        2 => duplicates::ScanScopeKind::Selection,
        1 => duplicates::ScanScopeKind::Filtered,
        _ => duplicates::ScanScopeKind::EntireFolder,
    };
    let dist = w
        .get_duplicate_similar_distance()
        .clamp(0, duplicates::phash::MAX_SIMILAR_DISTANCE as i32) as u32;
    let similar = duplicates::SimilarOptions {
        max_distance: dist,
        ignore_raw_pairs: w.get_duplicate_ignore_raw_pairs(),
        ignore_different_aspect_ratios: w.get_duplicate_ignore_aspect_ratio(),
        include_videos: w.get_duplicate_include_videos() && w.get_duplicate_ffmpeg_available(),
    };
    DraftConfig {
        mode,
        scope,
        similar,
    }
}

/// Update only the modal's derived labels/buttons from the current draft and cached counts
/// (fast O(1) — safe to run on every slider tick without touching live state).
fn sync_draft_derived_ui(w: &AppWindow, s: &State, draft: &DraftConfig) {
    let (selection_count, filtered_count, folder_count) = s.duplicate_modal_counts;
    let (active_count, note) = match draft.scope {
        duplicates::ScanScopeKind::Selection => {
            if selection_count < 2 {
                (
                    selection_count,
                    format!(
                        "Only {selection_count} {} selected — select at least 2 files, or switch scope below.",
                        if selection_count == 1 {
                            "file"
                        } else {
                            "files"
                        }
                    ),
                )
            } else {
                (
                    selection_count,
                    format!(
                        "Scanning current selection ({selection_count} files) — not the entire folder ({folder_count} files)."
                    ),
                )
            }
        }
        duplicates::ScanScopeKind::Filtered => {
            if filtered_count < 2 {
                (
                    filtered_count,
                    format!(
                        "Only {filtered_count} {} match your active filter — broaden filters or switch to Entire folder.",
                        if filtered_count == 1 { "file" } else { "files" }
                    ),
                )
            } else {
                (
                    filtered_count,
                    format!(
                        "Scanning active filter ({filtered_count} files) — not the entire folder ({folder_count} files)."
                    ),
                )
            }
        }
        duplicates::ScanScopeKind::EntireFolder => {
            if folder_count < 2 {
                (
                    folder_count,
                    "Need at least 2 files in this folder to scan for duplicates.".to_string(),
                )
            } else {
                (
                    folder_count,
                    format!("Scanning entire open folder ({folder_count} files)."),
                )
            }
        }
    };

    let dist = draft
        .similar
        .max_distance
        .min(duplicates::phash::MAX_SIMILAR_DISTANCE);
    w.set_duplicate_can_start(active_count >= 2);
    w.set_duplicate_scope_note(note.into());
    w.set_duplicate_similar_percent(duplicates::phash::similarity_percent(dist) as i32);
    w.set_duplicate_similar_hint(duplicates::phash::distance_hint(dist).into());
}

fn open_setup_modal(w: &AppWindow, state: &Arc<Mutex<State>>) {
    {
        let mut s = state.lock().unwrap();
        if s.scanning || s.duplicate_scanning {
            return;
        }
        let all_set: HashSet<&Path> = s.all.iter().map(|e| e.path.as_path()).collect();
        let folder_count = s.all.len();

        let (initial_scope, sel_count, filt_count, has_sel, has_filt) = if !s.duplicate_mode {
            // Opening from normal gallery: capture frozen Selection / Filter scopes.
            let sel_paths = live_selection_paths(&s);
            let has_sel = !sel_paths.is_empty();
            let has_filt = s.filter.has_active_filters();
            let filt_paths = if has_filt {
                live_filtered_paths(&s)
            } else {
                Vec::new()
            };
            let sel_count = sel_paths.len();
            let filt_count = filt_paths.len();
            s.duplicate_frozen_selection = if has_sel { Some(sel_paths) } else { None };
            s.duplicate_frozen_filtered = if has_filt { Some(filt_paths) } else { None };
            let scope = if has_sel {
                duplicates::ScanScopeKind::Selection
            } else if has_filt {
                duplicates::ScanScopeKind::Filtered
            } else {
                duplicates::ScanScopeKind::EntireFolder
            };
            (scope, sel_count, filt_count, has_sel, has_filt)
        } else {
            // Reopening Options while in duplicate mode: count still-existing paths WITHOUT
            // mutating the frozen scope lists, so Trash -> Options -> Cancel -> Undo keeps the
            // restored file inside the original frozen scope!
            let sel_count = s
                .duplicate_frozen_selection
                .as_deref()
                .map_or(0, |p| prune_existing(p, &all_set).len());
            let filt_count = s
                .duplicate_frozen_filtered
                .as_deref()
                .map_or(0, |p| prune_existing(p, &all_set).len());
            let has_sel = sel_count > 0;
            let has_filt = filt_count > 0;
            let scope = match s.duplicate_scope_kind {
                duplicates::ScanScopeKind::Selection if has_sel => {
                    duplicates::ScanScopeKind::Selection
                }
                duplicates::ScanScopeKind::Filtered if has_filt => {
                    duplicates::ScanScopeKind::Filtered
                }
                _ => duplicates::ScanScopeKind::EntireFolder,
            };
            (scope, sel_count, filt_count, has_sel, has_filt)
        };

        s.duplicate_modal_counts = (sel_count, filt_count, folder_count);
        s.duplicate_modal_phase = 1;

        let active_mode = s
            .duplicate_report
            .as_ref()
            .filter(|_| s.duplicate_mode)
            .map_or(s.duplicate_mode_kind, |r| r.mode);

        // Seed modal draft properties from committed state without mutating active bar state.
        w.set_duplicate_mode_kind(match active_mode {
            duplicates::DuplicateModeKind::Exact => 0,
            duplicates::DuplicateModeKind::Similar => 1,
        });
        w.set_duplicate_scope_kind(match initial_scope {
            duplicates::ScanScopeKind::EntireFolder => 0,
            duplicates::ScanScopeKind::Filtered => 1,
            duplicates::ScanScopeKind::Selection => 2,
        });
        w.set_duplicate_scope_has_selection(has_sel);
        w.set_duplicate_scope_has_filter(has_filt);
        w.set_duplicate_scope_selection_count(sel_count as i32);
        w.set_duplicate_scope_filtered_count(filt_count as i32);
        w.set_duplicate_scope_folder_count(folder_count as i32);
        w.set_duplicate_similar_distance(s.duplicate_similar_options.max_distance as i32);
        w.set_duplicate_ignore_raw_pairs(s.duplicate_similar_options.ignore_raw_pairs);
        w.set_duplicate_ignore_aspect_ratio(
            s.duplicate_similar_options.ignore_different_aspect_ratios,
        );
        w.set_duplicate_include_videos(s.duplicate_similar_options.include_videos);

        let draft = DraftConfig {
            mode: active_mode,
            scope: initial_scope,
            similar: s.duplicate_similar_options,
        };
        sync_draft_derived_ui(w, &s, &draft);
    }

    // Check FFmpeg availability off the UI thread (lightweight `-version` check).
    if let Some(avail) = duplicates::phash::is_ffmpeg_available_cached() {
        w.set_duplicate_ffmpeg_available(avail);
        if !avail {
            w.set_duplicate_include_videos(false);
        }
    } else {
        w.set_duplicate_ffmpeg_available(true);
        let weak = w.as_weak();
        std::thread::spawn(move || {
            let avail = duplicates::phash::is_ffmpeg_available();
            let _ = weak.upgrade_in_event_loop(move |w| {
                w.set_duplicate_ffmpeg_available(avail);
                if !avail {
                    w.set_duplicate_include_videos(false);
                }
            });
        });
    }

    w.set_duplicate_modal_phase(1);
}

fn resolve_scope_entries(s: &State, scope: duplicates::ScanScopeKind) -> Vec<ImageEntry> {
    let entry_map: HashMap<&Path, &ImageEntry> =
        s.all.iter().map(|e| (e.path.as_path(), e)).collect();
    match scope {
        duplicates::ScanScopeKind::Selection => s
            .duplicate_frozen_selection
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter_map(|p| entry_map.get(p.as_path()).map(|e| (*e).clone()))
            .collect(),
        duplicates::ScanScopeKind::Filtered => s
            .duplicate_frozen_filtered
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter_map(|p| entry_map.get(p.as_path()).map(|e| (*e).clone()))
            .collect(),
        duplicates::ScanScopeKind::EntireFolder => s.all.clone(),
    }
}

/// Recompute the cached empty-state similarity hint whenever `duplicate_report` changes
/// (never inside `projection::models()`, so window resizes stay O(1)).
pub(crate) fn refresh_empty_hint(s: &mut State) {
    let is_empty_similar = s.duplicate_mode
        && s.duplicate_report.as_ref().is_some_and(|r| {
            r.mode == duplicates::DuplicateModeKind::Similar && r.groups.is_empty()
        });
    if !is_empty_similar {
        s.duplicate_empty_hint.clear();
        return;
    }
    let cur_pct = duplicates::phash::similarity_percent(s.duplicate_similar_options.max_distance);
    s.duplicate_empty_hint = s
        .duplicate_similar_index
        .as_ref()
        .and_then(|idx| {
            idx.looser_match_hint(s.duplicate_similar_options, &s.all, &s.edits, &s.pairs)
        })
        .map(|(pct, groups)| {
            format!(
                "No similar matches at {cur_pct}% — {groups} {} at {pct}%. Lower the similarity slider above to view.",
                if groups == 1 { "group" } else { "groups" }
            )
        })
        .unwrap_or_else(|| {
            format!(
                "No similar matches at {cur_pct}%. Lower the similarity slider or adjust Options."
            )
        });
}

/// Apply selection preservation/re-run rules after live regrouping:
/// - If a preset was active, re-run that preset on the new groups (guarantees >= 1 keeper/group).
/// - Otherwise preserve any manually checked paths still visible, unchecking the recommended
///   keeper in any split group that would otherwise have 100% of its files selected.
pub(crate) fn apply_regroup_selection(s: &mut State, report: &duplicates::DuplicateReport) {
    let entry_map: HashMap<PathBuf, &ImageEntry> =
        s.all.iter().map(|e| (e.path.clone(), e)).collect();
    let ctx = duplicates::PresetContext::empty(&s.edits, &entry_map, &s.pairs);

    if let Some(preset) = s.duplicate_last_preset {
        let chosen = duplicates::select_by_preset(&report.groups, preset, &ctx);
        s.selection.enter();
        s.selection.set_selected(chosen);
        return;
    }

    let visible_set: HashSet<&Path> = report
        .groups
        .iter()
        .flat_map(|g| g.paths.iter().map(PathBuf::as_path))
        .collect();
    s.selection
        .selected
        .retain(|p| visible_set.contains(p.as_path()));
    for group in &report.groups {
        if group.paths.len() >= 2
            && group.paths.iter().all(|p| s.selection.selected.contains(p))
            && let Some(keeper) = duplicates::recommended_keeper(report.mode, group, &ctx)
        {
            s.selection.selected.remove(keeper);
        }
    }
    s.selection.anchor = None;
}

fn enter_duplicate_mode_snapshot(w: &AppWindow, s: &mut State) {
    if !s.duplicate_mode {
        s.pre_dup_group_mode = w.get_group_mode();
        s.pre_dup_pair_files = w.get_pair_files();
        s.pre_dup_sort_column = s.sort_column;
        s.pre_dup_descending = s.descending;
        s.pre_dup_selection_active = s.selection.active && !s.selection.selected.is_empty();
        s.pre_dup_selection_paths = s.selection.selected.clone();
    }
}

fn start_duplicate_scan(
    w: &AppWindow,
    state: &Arc<Mutex<State>>,
    dup_cancel: &Rc<RefCell<Arc<AtomicBool>>>,
) {
    enum LaunchPlan {
        InstantRegroup(duplicates::DuplicateReport),
        RunExact {
            paths: Vec<PathBuf>,
            scope: duplicates::ScanScopeKind,
            scan_id: u64,
        },
        RunSimilar {
            entries: Vec<ImageEntry>,
            scope: duplicates::ScanScopeKind,
            options: duplicates::SimilarOptions,
            edits: HashMap<PathBuf, crate::app::library::records::Edit>,
            pairs: HashMap<PathBuf, PathBuf>,
            scan_id: u64,
        },
    }

    let plan = {
        let mut s = state.lock().unwrap();
        if s.scanning || s.duplicate_scanning {
            return;
        }
        let draft = read_modal_draft(w);

        // Refresh counts against current catalog at Start in case watcher ran while modal was open.
        let all_set: HashSet<&Path> = s.all.iter().map(|e| e.path.as_path()).collect();
        let sel_count = s
            .duplicate_frozen_selection
            .as_deref()
            .map_or(0, |p| prune_existing(p, &all_set).len());
        let filt_count = s
            .duplicate_frozen_filtered
            .as_deref()
            .map_or(0, |p| prune_existing(p, &all_set).len());
        s.duplicate_modal_counts = (sel_count, filt_count, s.all.len());

        let scope_entries = resolve_scope_entries(&s, draft.scope);
        if scope_entries.len() < 2 {
            sync_draft_derived_ui(w, &s, &draft);
            return;
        }

        // Fast path: already in Similar mode with a fresh index covering the exact requested
        // scope & video setting -> regroup instantaneously without re-decoding a single image!
        let scope_set: HashSet<&Path> = scope_entries.iter().map(|e| e.path.as_path()).collect();
        let can_instant_regroup = s.duplicate_mode
            && draft.mode == duplicates::DuplicateModeKind::Similar
            && s.duplicate_scope_kind == draft.scope
            && s.duplicate_similar_index.as_ref().is_some_and(|idx| {
                (!draft.similar.include_videos || idx.includes_videos)
                    && idx.matches_fresh_scope(&scope_set)
            });

        if can_instant_regroup {
            s.duplicate_mode_kind = draft.mode;
            s.duplicate_scope_kind = draft.scope;
            s.duplicate_similar_options = draft.similar;
            let report = s.duplicate_similar_index.as_ref().unwrap().regroup(
                draft.similar,
                &s.all,
                &s.edits,
                &s.pairs,
            );
            s.duplicate_modal_phase = 0;
            apply_regroup_selection(&mut s, &report);
            s.duplicate_report = Some(report.clone());
            refresh_empty_hint(&mut s);
            LaunchPlan::InstantRegroup(report)
        } else {
            s.duplicate_scanning = true;
            s.duplicate_modal_phase = 2;
            s.duplicate_scan_id = s.duplicate_scan_id.wrapping_add(1);
            let scan_id = s.duplicate_scan_id;
            match draft.mode {
                duplicates::DuplicateModeKind::Exact => LaunchPlan::RunExact {
                    paths: scope_entries.into_iter().map(|e| e.path).collect(),
                    scope: draft.scope,
                    scan_id,
                },
                duplicates::DuplicateModeKind::Similar => LaunchPlan::RunSimilar {
                    entries: scope_entries,
                    scope: draft.scope,
                    options: draft.similar,
                    edits: s.edits.clone(),
                    pairs: s.pairs.clone(),
                    scan_id,
                },
            }
        }
    };

    match plan {
        LaunchPlan::InstantRegroup(report) => {
            w.set_duplicate_modal_phase(0);
            let mut s = state.lock().unwrap();
            project_with_selection(w, &mut s, None, None);
            let group_count = report.groups.len();
            let dup_files = report.total_duplicate_files();
            let pct =
                duplicates::phash::similarity_percent(s.duplicate_similar_options.max_distance);
            drop(s);
            notice(
                w,
                Ok(if group_count == 0 {
                    format!("No similar matches at {pct}%")
                } else {
                    format!(
                        "Showing {dup_files} similar items across {group_count} {} at {pct}%",
                        if group_count == 1 { "group" } else { "groups" }
                    )
                }),
            );
        }
        LaunchPlan::RunExact {
            paths,
            scope,
            scan_id,
        } => {
            let cancel = Arc::new(AtomicBool::new(false));
            *dup_cancel.borrow_mut() = cancel.clone();
            state.lock().unwrap().duplicate_cancel = Some(cancel.clone());

            w.set_duplicate_scan_stage("Stage 1/3 · Checking file sizes…".into());
            w.set_duplicate_scan_completed(0);
            w.set_duplicate_scan_total(paths.len() as i32);
            w.set_duplicate_scan_progress(0.0);
            w.set_duplicate_modal_phase(2);

            let weak = w.as_weak();
            let s_worker = state.clone();
            std::thread::spawn(move || {
                let cancel_ref = cancel.clone();
                let weak_prog = weak.clone();
                let s_prog = s_worker.clone();
                let mut last_emit = Instant::now() - Duration::from_secs(1);
                let report = duplicates::scan_duplicates(
                    &paths,
                    move || cancel_ref.load(Ordering::Relaxed),
                    move |prog| {
                        let now = Instant::now();
                        let is_edge = prog.completed == 0 || prog.completed >= prog.total;
                        if !is_edge && now.duration_since(last_emit) < Duration::from_millis(60) {
                            return;
                        }
                        last_emit = now;
                        let s_check = s_prog.clone();
                        let _ = weak_prog.upgrade_in_event_loop(move |w| {
                            let s = s_check.lock().unwrap();
                            if s.duplicate_scan_id != scan_id || !s.duplicate_scanning {
                                return;
                            }
                            let (stage_text, base, span) = match prog.stage {
                                duplicates::ScanStage::Sizes => {
                                    ("Stage 1/3 · Checking file sizes…", 0.0_f32, 0.15_f32)
                                }
                                duplicates::ScanStage::PartialHash => {
                                    ("Stage 2/3 · Partial hashing…", 0.15_f32, 0.35_f32)
                                }
                                duplicates::ScanStage::FullHash => {
                                    ("Stage 3/3 · Verifying exact matches…", 0.50_f32, 0.50_f32)
                                }
                                _ => ("Scanning…", 0.0_f32, 1.0_f32),
                            };
                            let frac = if prog.total > 0 {
                                (prog.completed as f32 / prog.total as f32).clamp(0.0, 1.0)
                            } else {
                                1.0
                            };
                            w.set_duplicate_scan_stage(stage_text.into());
                            w.set_duplicate_scan_completed(prog.completed as i32);
                            w.set_duplicate_scan_total(prog.total as i32);
                            w.set_duplicate_scan_progress((base + span * frac).clamp(0.0, 1.0));
                        });
                    },
                );

                let _ = weak.upgrade_in_event_loop(move |w| {
                    let mut s = s_worker.lock().unwrap();
                    if s.duplicate_scan_id != scan_id {
                        return;
                    }
                    s.duplicate_scanning = false;
                    s.duplicate_cancel = None;
                    s.duplicate_modal_phase = 0;
                    w.set_duplicate_modal_phase(0);
                    if report.cancelled {
                        drop(s);
                        notice(&w, Ok("Duplicate scan cancelled".into()));
                        return;
                    }
                    let warning_suffix = format_warning_suffix(report.warnings.len());
                    if report.groups.is_empty() {
                        let scanned = report.scanned_files;
                        // Keep any existing duplicate session intact (e.g. if user tried an Exact
                        // rescan from an active Similar session and found no exact matches).
                        drop(s);
                        notice(
                            &w,
                            Ok(format!(
                                "No exact duplicates found across {scanned} media {}{warning_suffix}",
                                if scanned == 1 { "file" } else { "files" }
                            )),
                        );
                        return;
                    }
                    enter_duplicate_mode_snapshot(&w, &mut s);
                    let group_count = report.groups.len();
                    let dup_files = report.total_duplicate_files();
                    s.duplicate_mode = true;
                    s.duplicate_mode_kind = duplicates::DuplicateModeKind::Exact;
                    s.duplicate_scope_kind = scope;
                    s.duplicate_similar_index = None;
                    s.duplicate_last_preset = None;
                    s.duplicate_report = Some(report);
                    refresh_empty_hint(&mut s);
                    s.selection.enter();
                    s.selection.clear();
                    w.set_filters_open(false);
                    w.set_duplicate_mode(true);
                    w.set_select_mode(true);
                    project_with_selection(&w, &mut s, None, None);
                    drop(s);
                    notice(
                        &w,
                        Ok(format!(
                            "Found {dup_files} exact duplicates across {group_count} {}{warning_suffix}",
                            if group_count == 1 { "group" } else { "groups" }
                        )),
                    );
                });
            });
        }
        LaunchPlan::RunSimilar {
            entries,
            scope,
            options,
            edits,
            pairs,
            scan_id,
        } => {
            let cancel = Arc::new(AtomicBool::new(false));
            *dup_cancel.borrow_mut() = cancel.clone();
            state.lock().unwrap().duplicate_cancel = Some(cancel.clone());

            w.set_duplicate_scan_stage("Stage 1 · Checking exact matches…".into());
            w.set_duplicate_scan_completed(0);
            w.set_duplicate_scan_total(entries.len() as i32);
            w.set_duplicate_scan_progress(0.0);
            w.set_duplicate_modal_phase(2);

            let weak = w.as_weak();
            let s_worker = state.clone();
            std::thread::spawn(move || {
                let weak_prog = weak.clone();
                let s_prog = s_worker.clone();
                let mut last_emit = Instant::now() - Duration::from_secs(1);
                let (report, index) = duplicates::scan_similar(
                    &entries,
                    options,
                    &edits,
                    &pairs,
                    cancel.clone(),
                    move |prog| {
                        let now = Instant::now();
                        let is_edge = prog.completed == 0 || prog.completed >= prog.total;
                        if !is_edge && now.duration_since(last_emit) < Duration::from_millis(60) {
                            return;
                        }
                        last_emit = now;
                        let s_check = s_prog.clone();
                        let _ = weak_prog.upgrade_in_event_loop(move |w| {
                            let s = s_check.lock().unwrap();
                            if s.duplicate_scan_id != scan_id || !s.duplicate_scanning {
                                return;
                            }
                            let (stage_text, base, span) = match prog.stage {
                                duplicates::ScanStage::Sizes => {
                                    ("Stage 1 · Checking exact matches…", 0.0_f32, 0.08_f32)
                                }
                                duplicates::ScanStage::PartialHash => (
                                    "Stage 1 · Partial hashing exact candidates…",
                                    0.08_f32,
                                    0.06_f32,
                                ),
                                duplicates::ScanStage::FullHash => {
                                    ("Stage 1 · Verifying exact matches…", 0.14_f32, 0.06_f32)
                                }
                                duplicates::ScanStage::HashingPhotos => {
                                    ("Stage 2 · Analyzing photos…", 0.20_f32, 0.55_f32)
                                }
                                duplicates::ScanStage::HashingVideos => {
                                    ("Stage 3 · Sampling video frames…", 0.75_f32, 0.18_f32)
                                }
                                duplicates::ScanStage::Grouping => {
                                    ("Grouping similar media…", 0.93_f32, 0.07_f32)
                                }
                            };
                            let frac = if prog.total > 0 {
                                (prog.completed as f32 / prog.total as f32).clamp(0.0, 1.0)
                            } else {
                                1.0
                            };
                            w.set_duplicate_scan_stage(stage_text.into());
                            w.set_duplicate_scan_completed(prog.completed as i32);
                            w.set_duplicate_scan_total(prog.total as i32);
                            w.set_duplicate_scan_progress((base + span * frac).clamp(0.0, 1.0));
                        });
                    },
                );

                let _ = weak.upgrade_in_event_loop(move |w| {
                    let mut s = s_worker.lock().unwrap();
                    if s.duplicate_scan_id != scan_id {
                        return;
                    }
                    s.duplicate_scanning = false;
                    s.duplicate_cancel = None;
                    s.duplicate_modal_phase = 0;
                    w.set_duplicate_modal_phase(0);
                    if report.cancelled {
                        drop(s);
                        notice(&w, Ok("Similar scan cancelled".into()));
                        return;
                    }
                    let warning_suffix = format_warning_suffix(report.warnings.len());

                    // If fewer than 2 readable files remained when the worker ran, keep any prior
                    // session intact and show a clear notice rather than showing a dead slider.
                    let Some(mut index) = index else {
                        let scanned = report.scanned_files;
                        drop(s);
                        notice(
                            &w,
                            Ok(format!(
                                "Need at least 2 readable files for a similar scan ({scanned} readable){warning_suffix}"
                            )),
                        );
                        return;
                    };

                    // Reconcile against current catalog in case files changed during scan.
                    let existing: HashSet<&Path> = s.all.iter().map(|e| e.path.as_path()).collect();
                    index.invalidate_stale(&existing);
                    let final_report = index.regroup(options, &s.all, &s.edits, &s.pairs);

                    enter_duplicate_mode_snapshot(&w, &mut s);
                    let group_count = final_report.groups.len();
                    let dup_files = final_report.total_duplicate_files();
                    let pct = duplicates::phash::similarity_percent(options.max_distance);

                    s.duplicate_mode = true;
                    s.duplicate_mode_kind = duplicates::DuplicateModeKind::Similar;
                    s.duplicate_scope_kind = scope;
                    s.duplicate_similar_options = options;
                    s.duplicate_similar_index = Some(index);
                    s.duplicate_last_preset = None;
                    s.duplicate_report = Some(final_report);
                    refresh_empty_hint(&mut s);
                    s.selection.enter();
                    s.selection.clear();
                    w.set_filters_open(false);
                    w.set_duplicate_mode(true);
                    w.set_select_mode(true);
                    project_with_selection(&w, &mut s, None, None);
                    drop(s);

                    notice(
                        &w,
                        Ok(if group_count == 0 {
                            format!(
                                "No similar matches at {pct}% — lower the slider to broaden{warning_suffix}"
                            )
                        } else {
                            format!(
                                "Found {dup_files} similar items across {group_count} {} at {pct}%{warning_suffix}",
                                if group_count == 1 { "group" } else { "groups" }
                            )
                        }),
                    );
                });
            });
        }
    }
}

fn format_warning_suffix(warning_count: usize) -> String {
    if warning_count == 0 {
        String::new()
    } else {
        format!(
            " · {warning_count} {} could not be read",
            if warning_count == 1 { "file" } else { "files" }
        )
    }
}

pub(crate) fn wire(w: &AppWindow, ctx: &LibraryCtx) {
    let state = &ctx.state;
    let dup_cancel = &ctx.dup_cancel;

    // Toolbar Duplicates button: exit if already in duplicate mode, else open setup modal.
    {
        let weak = w.as_weak();
        let s = state.clone();
        w.on_toggle_duplicate_mode(move || {
            let Some(w) = weak.upgrade() else { return };
            let is_dup = s.lock().unwrap().duplicate_mode;
            if is_dup {
                let mut s = s.lock().unwrap();
                exit_duplicate_mode_in_state(&w, &mut s, true);
                project_with_selection(&w, &mut s, None, None);
            } else {
                open_setup_modal(&w, &s);
            }
        });
    }

    // Reopen setup modal from DuplicatesBar (keeps frozen scopes & active settings).
    {
        let weak = w.as_weak();
        let s = state.clone();
        w.on_duplicate_open_options(move || {
            let Some(w) = weak.upgrade() else { return };
            open_setup_modal(&w, &s);
        });
    }

    // Dismiss Phase 1 setup modal without mutating any committed duplicate state or selection.
    {
        let weak = w.as_weak();
        let s = state.clone();
        w.on_duplicate_close_modal(move || {
            let Some(w) = weak.upgrade() else { return };
            let mut s = s.lock().unwrap();
            if s.duplicate_modal_phase == 1 {
                s.duplicate_modal_phase = 0;
                w.set_duplicate_modal_phase(0);
            }
        });
    }

    // Modal option changes update only draft labels/hints — never live state or DuplicatesBar.
    {
        let weak = w.as_weak();
        let s = state.clone();
        w.on_duplicate_config_changed(move || {
            let Some(w) = weak.upgrade() else { return };
            let s = s.lock().unwrap();
            let draft = read_modal_draft(&w);
            sync_draft_derived_ui(&w, &s, &draft);
        });
    }

    // Start scan from setup modal.
    {
        let weak = w.as_weak();
        let s = state.clone();
        let dup_cancel = dup_cancel.clone();
        w.on_duplicate_start_scan(move || {
            let Some(w) = weak.upgrade() else { return };
            start_duplicate_scan(&w, &s, &dup_cancel);
        });
    }

    // Cancel an in-progress Phase 2 scan (leaves any previously active duplicate report intact).
    {
        let weak = w.as_weak();
        let s = state.clone();
        let dup_cancel = dup_cancel.clone();
        w.on_duplicate_cancel_scan(move || {
            dup_cancel.borrow().store(true, Ordering::Relaxed);
            let was_scanning = {
                let mut s = s.lock().unwrap();
                let prev = s.duplicate_scanning;
                s.duplicate_scanning = false;
                s.duplicate_modal_phase = 0;
                s.duplicate_scan_id = s.duplicate_scan_id.wrapping_add(1);
                if let Some(c) = s.duplicate_cancel.take() {
                    c.store(true, Ordering::Relaxed);
                }
                prev
            };
            if let Some(w) = weak.upgrade() {
                w.set_duplicate_modal_phase(0);
                if was_scanning {
                    notice(&w, Ok("Duplicate scan cancelled".into()));
                }
            }
        });
    }

    // Live similarity slider committed in DuplicatesBar -> instant regroup from SimilarScanIndex.
    {
        let weak = w.as_weak();
        let s = state.clone();
        w.on_duplicate_live_distance_changed(move |raw_dist| {
            let Some(w) = weak.upgrade() else { return };
            let dist = raw_dist.clamp(0, duplicates::phash::MAX_SIMILAR_DISTANCE as i32) as u32;
            let mut s = s.lock().unwrap();
            let active_similar = s.duplicate_mode
                && s.duplicate_report
                    .as_ref()
                    .is_some_and(|r| r.mode == duplicates::DuplicateModeKind::Similar);
            if !active_similar {
                return;
            }
            // Skip duplicate commits (e.g. 180ms timer fired right before mouse release).
            if dist == s.duplicate_similar_options.max_distance && s.duplicate_report.is_some() {
                return;
            }
            s.duplicate_similar_options.max_distance = dist;
            // Pure in-memory regroup — no synchronous `fs::metadata` walk on the UI thread
            // (stale files are already invalidated on watcher rescans, Trash, and Undo).
            let report = s.duplicate_similar_index.as_ref().map(|index| {
                index.regroup(s.duplicate_similar_options, &s.all, &s.edits, &s.pairs)
            });
            if let Some(report) = report {
                apply_regroup_selection(&mut s, &report);
                s.duplicate_report = Some(report);
                refresh_empty_hint(&mut s);
                project_with_selection(&w, &mut s, None, None);
            }
        });
    }

    // 1-click primary button (-1) and Auto-select… dropdown presets (0..).
    {
        let weak = w.as_weak();
        let s = state.clone();
        w.on_duplicate_select_preset(move |preset_idx| {
            let Some(w) = weak.upgrade() else { return };
            let (selected_count, preset) = {
                let mut s = s.lock().unwrap();
                let Some(ref report) = s.duplicate_report else {
                    return;
                };
                let mode = report.mode;
                let preset = if preset_idx < 0 {
                    duplicates::DuplicateSelectPreset::primary_for(mode)
                } else {
                    let Some(p) =
                        duplicates::DuplicateSelectPreset::from_menu_index(mode, preset_idx)
                    else {
                        return;
                    };
                    p
                };
                let entry_map: HashMap<PathBuf, &ImageEntry> =
                    s.all.iter().map(|e| (e.path.clone(), e)).collect();
                let ctx = duplicates::PresetContext::empty(&s.edits, &entry_map, &s.pairs);
                let chosen = duplicates::select_by_preset(&report.groups, preset, &ctx);
                let count = chosen.len();
                s.duplicate_last_preset = Some(preset);
                s.selection.enter();
                s.selection.set_selected(chosen);
                sync_selection_rows(&w, &s);
                (count, preset)
            };
            if selected_count == 0
                && matches!(preset, duplicates::DuplicateSelectPreset::CopyNamedOnly)
            {
                notice(
                    &w,
                    Ok(
                        "No copy-named files (-1, (1), copy) found in these duplicate groups"
                            .into(),
                    ),
                );
            } else {
                let noun = if matches!(
                    preset,
                    duplicates::DuplicateSelectPreset::KeepHighestQuality
                ) {
                    if selected_count == 1 {
                        "lower-quality copy"
                    } else {
                        "lower-quality copies"
                    }
                } else if selected_count == 1 {
                    "duplicate"
                } else {
                    "duplicates"
                };
                notice(&w, Ok(format!("Selected {selected_count} {noun}")));
            }
        });
    }
}
