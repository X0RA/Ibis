use super as duplicates;
use crate::app::{
    AppWindow, State,
    library::{
        LibraryCtx,
        actions::notice,
        projection::{project_with_selection, sync_selection_rows},
    },
};
use slint::ComponentHandle;
use std::{
    cell::RefCell,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex},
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
    s.duplicate_report = None;
    s.selection.exit();
    w.set_duplicate_mode(false);
    w.set_select_mode(false);
    w.set_selected_count(0);
    if restore_group_and_pair {
        w.set_group_mode(s.pre_dup_group_mode);
        w.set_pair_files(s.pre_dup_pair_files);
        s.filter.pair = s.pre_dup_pair_files;
    }
}

fn start_duplicate_scan(
    w: &AppWindow,
    state: &Arc<Mutex<State>>,
    dup_cancel: &Rc<RefCell<Arc<std::sync::atomic::AtomicBool>>>,
) {
    let (paths, scan_id) = {
        let mut s = state.lock().unwrap();
        if s.scanning || s.duplicate_scanning {
            return;
        }
        if s.all.len() < 2 {
            notice(w, Ok("Need at least 2 files to scan for duplicates".into()));
            return;
        }
        s.duplicate_scanning = true;
        s.duplicate_scan_id = s.duplicate_scan_id.wrapping_add(1);
        let paths: Vec<PathBuf> = s.all.iter().map(|e| e.path.clone()).collect();
        (paths, s.duplicate_scan_id)
    };
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    *dup_cancel.borrow_mut() = cancel.clone();

    w.set_duplicate_scan_stage("Stage 1/3 · Checking file sizes…".into());
    w.set_duplicate_scan_completed(0);
    w.set_duplicate_scan_total(paths.len() as i32);
    w.set_duplicate_scan_progress(0.0);
    w.set_duplicate_scanning(true);

    let weak = w.as_weak();
    let s_worker = state.clone();
    std::thread::spawn(move || {
        let cancel_ref = cancel.clone();
        let weak_prog = weak.clone();
        let s_prog = s_worker.clone();
        let mut last_emit = Instant::now() - Duration::from_secs(1);
        let report = duplicates::scan_duplicates(
            &paths,
            move || cancel_ref.load(std::sync::atomic::Ordering::Relaxed),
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
            w.set_duplicate_scanning(false);
            if report.cancelled {
                drop(s);
                notice(&w, Ok("Duplicate scan cancelled".into()));
                return;
            }
            let warning_suffix = if report.warnings.is_empty() {
                String::new()
            } else {
                format!(
                    " · {} {} could not be read",
                    report.warnings.len(),
                    if report.warnings.len() == 1 {
                        "file"
                    } else {
                        "files"
                    }
                )
            };
            if report.groups.is_empty() {
                let scanned = report.scanned_files;
                if s.duplicate_mode {
                    exit_duplicate_mode_in_state(&w, &mut s, true);
                    project_with_selection(&w, &mut s, None, None);
                }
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
            if !s.duplicate_mode {
                s.pre_dup_group_mode = w.get_group_mode();
                s.pre_dup_pair_files = w.get_pair_files();
            }
            let group_count = report.groups.len();
            let dup_files = report.total_duplicate_files();
            s.duplicate_mode = true;
            s.duplicate_report = Some(report);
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
                    "Found {dup_files} duplicates across {group_count} {}{warning_suffix}",
                    if group_count == 1 { "group" } else { "groups" }
                )),
            );
        });
    });
}

pub(crate) fn wire(w: &AppWindow, ctx: &LibraryCtx) {
    let state = &ctx.state;
    let dup_cancel = &ctx.dup_cancel;
    // Duplicate scanner callbacks
    {
        let weak = w.as_weak();
        let s = state.clone();
        let dup_cancel = dup_cancel.clone();
        w.on_toggle_duplicate_mode(move || {
            let Some(w) = weak.upgrade() else { return };
            let is_dup = s.lock().unwrap().duplicate_mode;
            if is_dup {
                let mut s = s.lock().unwrap();
                exit_duplicate_mode_in_state(&w, &mut s, true);
                project_with_selection(&w, &mut s, None, None);
            } else {
                start_duplicate_scan(&w, &s, &dup_cancel);
            }
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        let dup_cancel = dup_cancel.clone();
        w.on_duplicate_rescan(move || {
            let Some(w) = weak.upgrade() else { return };
            start_duplicate_scan(&w, &s, &dup_cancel);
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        let dup_cancel = dup_cancel.clone();
        w.on_duplicate_cancel_scan(move || {
            dup_cancel
                .borrow()
                .store(true, std::sync::atomic::Ordering::Relaxed);
            s.lock().unwrap().duplicate_scanning = false;
            if let Some(w) = weak.upgrade() {
                w.set_duplicate_scanning(false);
            }
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        w.on_duplicate_select_preset(move |preset_idx| {
            let Some(w) = weak.upgrade() else { return };
            let Some(preset) = duplicates::DuplicateSelectPreset::from_index(preset_idx) else {
                return;
            };
            let selected_count = {
                let mut s = s.lock().unwrap();
                let Some(ref report) = s.duplicate_report else {
                    return;
                };
                let chosen = duplicates::select_by_preset(&report.groups, preset, &s.edits);
                let count = chosen.len();
                s.selection.enter();
                s.selection.set_selected(chosen);
                sync_selection_rows(&w, &s);
                count
            };
            if selected_count == 0 && matches!(preset, duplicates::DuplicateSelectPreset::CopyNamed)
            {
                notice(
                    &w,
                    Ok(
                        "No copy-named files (-1, (1), copy) found in these duplicate groups"
                            .into(),
                    ),
                );
            } else {
                notice(
                    &w,
                    Ok(format!(
                        "Selected {selected_count} {}",
                        if selected_count == 1 {
                            "duplicate"
                        } else {
                            "duplicates"
                        }
                    )),
                );
            }
        });
    }
}
