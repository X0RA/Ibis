use super::browser::{
    BrowserState, Task, launch, request_page_thumbnails, save_import_settings, update_example_path,
};
use crate::app::{AppWindow, PAGE_LIBRARY, State as AppState, file_actions};
use crate::devices::{ConflictAction, ConflictGate, ConflictReply, Request, SubfolderMode};
use slint::ComponentHandle;
use std::{
    cell::RefCell,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex},
};

pub(super) fn wire(
    w: &AppWindow,
    app_state: &Arc<Mutex<AppState>>,
    browser: &Rc<RefCell<BrowserState>>,
    on_open_folder: &super::OpenFolderFn,
) {
    // Import setup modal: open, choose destination, subfolder mode, start
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        w.on_import_open_setup(move || {
            let Some(w) = weak.upgrade() else { return };
            let state = browser.borrow();
            if state.selected.is_empty() || state.importing.is_some() {
                return;
            }
            update_example_path(&w, &state);
            w.set_import_setup_open(true);
        });
    }
    {
        let weak = w.as_weak();
        let app_state = app_state.clone();
        w.on_import_choose_dest(move || {
            let Some(w) = weak.upgrade() else { return };
            let current = w.get_import_dest().to_string();
            let initial = (!current.is_empty()).then(|| PathBuf::from(current));
            let weak = weak.clone();
            let app_state = app_state.clone();
            std::thread::spawn(move || {
                let chosen = file_actions::choose_import_folder(initial.as_deref());
                let _ = weak.upgrade_in_event_loop(move |w| {
                    if let Ok(Some(dir)) = chosen {
                        let dir = crate::paths::canonicalize(&dir).unwrap_or(dir);
                        let mode = w.get_import_subfolder_mode();
                        w.set_import_dest(dir.to_string_lossy().as_ref().into());
                        save_import_settings(&app_state, Some(&dir), mode);
                        w.invoke_import_subfolder_changed(mode);
                    }
                });
            });
        });
    }
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        let app_state = app_state.clone();
        w.on_import_subfolder_changed(move |mode| {
            if let Some(w) = weak.upgrade() {
                w.set_import_subfolder_mode(mode);
                save_import_settings(&app_state, None, mode);
                update_example_path(&w, &browser.borrow());
            }
        });
    }
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        let app_state = app_state.clone();
        w.on_import_start(move || {
            let Some(w) = weak.upgrade() else { return };
            let dest_str = w.get_import_dest().to_string();
            if dest_str.is_empty() {
                return;
            }
            let destination = PathBuf::from(&dest_str);
            let subfolders = SubfolderMode::from_index(w.get_import_subfolder_mode());
            save_import_settings(&app_state, Some(&destination), subfolders.index());

            let mut state = browser.borrow_mut();
            let items = state.selected_items();
            if items.is_empty() {
                w.set_import_setup_open(false);
                return;
            }
            // Pause thumbnails & previews while transferring originals so USB bandwidth goes to import.
            state.thumb_generation += 1;
            state.thumbnails = None;
            state.open_generation += 1;
            state.opening = None;
            state.opening_item = None;
            state.import_generation += 1;
            let generation = state.import_generation;
            let gate = ConflictGate::new();
            state.conflict_gate = Some(gate.clone());
            let total = items.len();
            let first_name = items[0].name.clone();

            w.set_import_setup_open(false);
            w.set_import_opening(false);
            w.set_import_open_status("".into());
            w.set_import_conflict_open(false);
            w.set_import_conflict_remember(false);
            w.set_import_summary_open(false);
            w.set_import_running(true);
            w.set_import_file_index(1);
            w.set_import_file_total(total as i32);
            w.set_import_current_name(first_name.into());
            w.set_import_progress(0.0);
            w.set_import_details("Preparing transfer…".into());

            let request = Request::Import {
                items,
                destination,
                subfolders,
                conflict_gate: gate,
            };
            match launch(Task::Import, generation, request, state.tx.clone()) {
                Ok(job) => state.importing = Some(job),
                Err(error) => {
                    state.conflict_gate = None;
                    w.set_import_running(false);
                    w.set_import_media_error(error.into());
                }
            }
        });
    }
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        w.on_import_cancel(move || {
            let mut state = browser.borrow_mut();
            if let Some(gate) = state.conflict_gate.take() {
                gate.cancel();
            }
            // Drop job to cancel GIO transfer; wait for ImportFinished or immediately clean up.
            state.importing = None;
            if let Some(w) = weak.upgrade() {
                w.set_import_conflict_open(false);
                w.set_import_details("Cancelling…".into());
            }
        });
    }
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        w.on_import_resolve_conflict(move |rename, apply_to_all| {
            let state = browser.borrow();
            if let Some(gate) = &state.conflict_gate {
                gate.respond(ConflictReply {
                    action: if rename {
                        ConflictAction::Rename
                    } else {
                        ConflictAction::Skip
                    },
                    apply_to_all,
                });
            }
            if let Some(w) = weak.upgrade() {
                w.set_import_conflict_open(false);
                w.set_import_conflict_remember(false);
            }
        });
    }
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        w.on_import_summary_back(move || {
            if let Some(w) = weak.upgrade() {
                w.set_import_summary_open(false);
                let mut state = browser.borrow_mut();
                request_page_thumbnails(&w, &mut state);
                w.invoke_focus_import_browser();
            }
        });
    }
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        let on_open_folder = on_open_folder.clone();
        w.on_import_summary_open_folder(move || {
            let dest = browser.borrow().last_summary_dest.clone();
            browser.borrow_mut().cancel_all();
            if let (Some(w), Some(dest)) = (weak.upgrade(), dest) {
                w.set_import_summary_open(false);
                w.set_import_running(false);
                w.set_active_page(PAGE_LIBRARY);
                on_open_folder(&w, dest);
            }
        });
    }
}
