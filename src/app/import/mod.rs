mod browser;
mod transfer_ui;

use crate::app::{
    AppWindow, PAGE_HOME, PAGE_IMPORT_BROWSER, PAGE_IMPORT_DEVICES, PAGE_LIBRARY, State as AppState,
};
use crate::devices::{self, DeviceLocator, Message, Request, Visibility, filter::Filter};
use browser::{
    BrowserState, PAGE_SIZE, Task, format_size, launch, read_filter, render_grid,
    request_page_thumbnails, reset_browser_ui, scan_devices, update_source_apps, wire_calendar,
};
use slint::{ComponentHandle, Image, Timer, TimerMode};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Duration,
};

pub(super) type OpenFolderFn = Rc<dyn Fn(&AppWindow, PathBuf)>;

pub struct Controller {
    _poll_timer: Timer,
    _discovery_timer: Timer,
}

pub fn install(
    w: &AppWindow,
    app_state: Arc<Mutex<AppState>>,
    on_open_preview: impl Fn(&AppWindow, PathBuf, String, bool) + 'static,
    on_open_folder: impl Fn(&AppWindow, PathBuf) + 'static,
) -> Controller {
    wire_calendar(w);
    w.set_import_supported(devices::is_supported());
    {
        let s = app_state.lock().unwrap();
        w.set_show_hidden_iphone_gallery(s.settings.show_hidden_iphone_gallery);
        w.set_import_subfolder_mode(s.settings.import_subfolder_mode);
        if let Some(dir) = &s.settings.last_import_dir
            && Path::new(dir).is_dir()
        {
            w.set_import_dest(dir.as_str().into());
        }
    }

    let browser = Rc::new(RefCell::new(BrowserState::new()));
    let discovery_busy = Arc::new(AtomicBool::new(false));
    let on_open_preview = Rc::new(on_open_preview);
    let on_open_folder: OpenFolderFn = Rc::new(on_open_folder);

    // Navigation: Home / Resume Library / Open Import
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        w.on_go_home(move || {
            browser.borrow_mut().cancel_all();
            if let Some(w) = weak.upgrade() {
                w.set_import_running(false);
                w.set_import_opening(false);
                w.set_import_conflict_open(false);
                w.set_import_setup_open(false);
                w.set_import_summary_open(false);
                w.set_active_page(PAGE_HOME);
                w.invoke_focus_home();
            }
        });
    }
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        w.on_resume_library(move || {
            browser.borrow_mut().cancel_all();
            if let Some(w) = weak.upgrade()
                && !w.get_folder().is_empty()
            {
                w.set_active_page(PAGE_LIBRARY);
                w.invoke_focus_library();
            }
        });
    }
    {
        let weak = w.as_weak();
        let busy = discovery_busy.clone();
        w.on_open_import(move || {
            if let Some(w) = weak.upgrade() {
                w.set_active_page(PAGE_IMPORT_DEVICES);
                w.invoke_focus_import_devices();
                scan_devices(weak.clone(), busy.clone());
            }
        });
    }

    // Settings: iPhone Hidden gallery toggle
    {
        let weak = w.as_weak();
        let app_state = app_state.clone();
        w.on_change_show_hidden_gallery(move |show| {
            let Some(w) = weak.upgrade() else { return };
            {
                let mut s = app_state.lock().unwrap();
                if s.settings_load_error {
                    w.set_settings_status(
                        "Settings could not be loaded; repair settings.json before saving.".into(),
                    );
                    return;
                }
                let mut next = s.settings.clone();
                next.show_hidden_iphone_gallery = show;
                let config_path = crate::paths::settings_path();
                if let Err(error) = next.save(&config_path) {
                    w.set_settings_status(format!("Could not save settings: {error}").into());
                    return;
                }
                s.settings = next;
            }
            w.set_show_hidden_iphone_gallery(show);
            if !show && w.get_import_gallery_filter() != 0 {
                w.set_import_gallery_filter(0);
                w.invoke_import_apply_filters();
            }
        });
    }

    // Device discovery refresh & periodic polling (only while on ImportDevices page)
    {
        let weak = w.as_weak();
        let busy = discovery_busy.clone();
        w.on_import_refresh_devices(move || scan_devices(weak.clone(), busy.clone()));
    }
    let discovery_timer = Timer::default();
    {
        let weak = w.as_weak();
        let busy = discovery_busy.clone();
        discovery_timer.start(TimerMode::Repeated, Duration::from_secs(3), move || {
            if let Some(w) = weak.upgrade()
                && w.get_active_page() == PAGE_IMPORT_DEVICES
                && !w.get_settings_open()
                && !w.get_viewer_open()
            {
                scan_devices(weak.clone(), busy.clone());
            }
        });
    }

    // Selecting a device opens ImportBrowser and starts scanning
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        w.on_import_device_selected(move |locator, name| {
            let Some(w) = weak.upgrade() else { return };
            let parsed: Result<DeviceLocator, _> = serde_json::from_str(locator.as_str());
            let Ok(device) = parsed else {
                w.set_import_devices_error("Could not parse device identifier.".into());
                return;
            };
            let phone = device.phone;
            let mut state = browser.borrow_mut();
            state.cancel_all();
            state.items.clear();
            state.visible.clear();
            state.selected.clear();
            state.selection_anchor = None;
            state.previews.clear();
            state.attempted.clear();
            state.filter = Filter::default();
            state.page = 0;
            state.list_done = false;
            reset_browser_ui(&w, name.as_str(), phone);
            render_grid(&w, &state);
            w.set_active_page(PAGE_IMPORT_BROWSER);
            w.invoke_focus_import_browser();
            let generation = state.generation;
            match launch(
                Task::List,
                generation,
                Request::List(device),
                state.tx.clone(),
            ) {
                Ok(job) => state.listing = Some(job),
                Err(error) => {
                    w.set_import_loading(false);
                    w.set_import_media_error(error.into());
                }
            }
        });
    }

    // Back from ImportBrowser to ImportDevices
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        let busy = discovery_busy.clone();
        w.on_import_back_to_devices(move || {
            browser.borrow_mut().cancel_all();
            if let Some(w) = weak.upgrade() {
                w.set_import_loading(false);
                w.set_import_opening(false);
                w.set_import_running(false);
                w.set_import_conflict_open(false);
                w.set_import_setup_open(false);
                w.set_import_summary_open(false);
                w.set_active_page(PAGE_IMPORT_DEVICES);
                w.invoke_focus_import_devices();
                scan_devices(weak.clone(), busy.clone());
            }
        });
    }

    // Filters, source app search, pagination, columns
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        w.on_import_apply_filters(move || {
            let Some(w) = weak.upgrade() else { return };
            let mut state = browser.borrow_mut();
            match read_filter(&w) {
                Ok(filter) => {
                    let gallery_changed = state.filter.gallery != filter.gallery;
                    if gallery_changed {
                        state.selected.clear();
                        state.selection_anchor = None;
                        w.set_import_source_app_filter("".into());
                        w.set_import_source_app_label("".into());
                    }
                    state.filter = filter;
                    if gallery_changed {
                        state.filter.source_app.clear();
                    }
                    state.page = 0;
                    state.refilter();
                    state.trim_previews();
                    w.set_import_filter_error("".into());
                    if w.get_import_phone_browser() {
                        update_source_apps(&w, &state, "");
                    }
                    render_grid(&w, &state);
                    request_page_thumbnails(&w, &mut state);
                }
                Err(error) => w.set_import_filter_error(error.into()),
            }
        });
    }
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        w.on_import_source_app_search(move |query| {
            if let Some(w) = weak.upgrade() {
                update_source_apps(&w, &browser.borrow(), query.as_str());
            }
        });
    }
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        w.on_import_page_requested(move |delta| {
            let Some(w) = weak.upgrade() else { return };
            let mut state = browser.borrow_mut();
            let max_page = state.visible.len().saturating_sub(1) / PAGE_SIZE;
            let next = if delta < 0 {
                state.page.saturating_sub(delta.unsigned_abs() as usize)
            } else {
                (state.page + delta as usize).min(max_page)
            };
            if next != state.page {
                state.page = next;
                state.trim_previews();
                render_grid(&w, &state);
                request_page_thumbnails(&w, &mut state);
            }
        });
    }
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        w.on_import_columns_changed(move || {
            if let Some(w) = weak.upgrade()
                && w.get_active_page() == PAGE_IMPORT_BROWSER
            {
                render_grid(&w, &browser.borrow());
            }
        });
    }

    // Selection actions
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        w.on_import_toggle_selected(move |uri, shift| {
            let Some(w) = weak.upgrade() else { return };
            let mut state = browser.borrow_mut();
            state.toggle_selection(uri.as_str(), shift);
            render_grid(&w, &state);
        });
    }
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        w.on_import_select_all(move || {
            let Some(w) = weak.upgrade() else { return };
            let mut state = browser.borrow_mut();
            let uris: Vec<String> = state
                .visible
                .iter()
                .map(|&i| state.items[i].uri.clone())
                .collect();
            for uri in uris {
                state.selected.insert(uri);
            }
            state.selection_anchor = None;
            render_grid(&w, &state);
        });
    }
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        w.on_import_clear_selection(move || {
            let Some(w) = weak.upgrade() else { return };
            let mut state = browser.borrow_mut();
            state.selected.clear();
            state.selection_anchor = None;
            render_grid(&w, &state);
        });
    }

    // Preview single file in ibis's built-in viewer (double-click or Preview button)
    let start_open = {
        let browser = browser.clone();
        Rc::new(move |w: &AppWindow, uri: String| {
            let mut state = browser.borrow_mut();
            if state.importing.is_some() {
                return;
            }
            let Some(item) = state.items.iter().find(|item| item.uri == uri).cloned() else {
                return;
            };
            if item.visibility == Visibility::Unknown {
                w.set_import_open_status("Cannot preview file with unknown gallery status.".into());
                return;
            }
            state.open_generation += 1;
            state.opening = None;
            state.opening_item = Some((item.name.clone(), item.video));
            w.set_import_opening(true);
            w.set_import_open_status(format!("Downloading {} for preview…", item.name).into());
            w.set_import_download_progress(0.0);
            w.set_import_download_total_known(item.size > 0);
            w.set_import_download_details(format!("0 B / {}", format_size(item.size)).into());
            let generation = state.open_generation;
            match launch(
                Task::Open,
                generation,
                Request::Open(item),
                state.tx.clone(),
            ) {
                Ok(job) => state.opening = Some(job),
                Err(error) => {
                    w.set_import_opening(false);
                    w.set_import_open_status(error.into());
                }
            }
        })
    };
    {
        let weak = w.as_weak();
        let start_open = start_open.clone();
        w.on_import_open_media(move |uri| {
            if let Some(w) = weak.upgrade() {
                start_open(&w, uri.to_string());
            }
        });
    }
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        let start_open = start_open.clone();
        w.on_import_open_selected(move || {
            let Some(w) = weak.upgrade() else { return };
            let uri = {
                let state = browser.borrow();
                if state.selected.len() == 1 {
                    state.selected.iter().next().cloned()
                } else {
                    None
                }
            };
            if let Some(uri) = uri {
                start_open(&w, uri);
            }
        });
    }
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        w.on_import_cancel_open(move || {
            let mut state = browser.borrow_mut();
            state.open_generation += 1;
            state.opening = None;
            state.opening_item = None;
            if let Some(w) = weak.upgrade() {
                w.set_import_opening(false);
                w.set_import_open_status("Preview download cancelled.".into());
            }
        });
    }

    transfer_ui::wire(w, &app_state, &browser, &on_open_folder);

    // Event pump for worker messages
    let poll_timer = Timer::default();
    {
        let weak = w.as_weak();
        let browser = browser.clone();
        let on_open_preview = on_open_preview.clone();
        let mut last_scan_refilter = std::time::Instant::now() - Duration::from_secs(10);
        let mut pending_items_dirty = false;
        poll_timer.start(TimerMode::Repeated, Duration::from_millis(50), move || {
            let Some(w) = weak.upgrade() else { return };
            let active_page = w.get_active_page();
            if active_page != PAGE_IMPORT_DEVICES && active_page != PAGE_IMPORT_BROWSER {
                let state = browser.borrow();
                if state.listing.is_none()
                    && state.thumbnails.is_none()
                    && state.opening.is_none()
                    && state.importing.is_none()
                {
                    return;
                }
            }
            let mut needs_render = false;
            let mut needs_thumbs = false;
            let mut updated_thumb_uris: Vec<String> = Vec::new();
            let mut open_ready: Option<(PathBuf, String, bool)> = None;

            {
                let mut state = browser.borrow_mut();
                while let Ok(event) = state.rx.try_recv() {
                    match event.task {
                        Task::List => {
                            if event.generation != state.generation {
                                continue;
                            }
                            match event.value {
                                Message::Status(status) => w.set_import_scan_status(status.into()),
                                Message::ScanProgress {
                                    count,
                                    folders,
                                    folder,
                                } => {
                                    w.set_import_scan_status(
                                        format!(
                                            "Scanning {folder}… {count} files in {folders} folders"
                                        )
                                        .into(),
                                    );
                                }
                                Message::Items(items) => {
                                    state.items.extend(items);
                                    pending_items_dirty = true;
                                }
                                Message::Done => {
                                    state.list_done = true;
                                    if pending_items_dirty {
                                        state.refilter();
                                        pending_items_dirty = false;
                                    }
                                    w.set_import_loading(false);
                                    if w.get_import_phone_browser() {
                                        update_source_apps(&w, &state, "");
                                    }
                                    needs_render = true;
                                    needs_thumbs = true;
                                }
                                Message::Warning(warning) => {
                                    w.set_import_media_error(warning.into())
                                }
                                Message::Error(error) => {
                                    state.list_done = true;
                                    if pending_items_dirty {
                                        state.refilter();
                                        pending_items_dirty = false;
                                        needs_render = true;
                                    }
                                    w.set_import_loading(false);
                                    w.set_import_media_error(error.into());
                                }
                                Message::Exit => {
                                    state.listing = None;
                                    if w.get_import_loading() {
                                        state.list_done = true;
                                        if pending_items_dirty {
                                            state.refilter();
                                            pending_items_dirty = false;
                                        }
                                        w.set_import_loading(false);
                                        needs_render = true;
                                        needs_thumbs = true;
                                    }
                                }
                                _ => {}
                            }
                        }
                        Task::Thumbnails => {
                            if event.generation != state.thumb_generation {
                                continue;
                            }
                            match event.value {
                                Message::Thumbnail { uri, path } => {
                                    state.attempted.insert(uri.clone());
                                    if let Some(path) = path
                                        && let Ok(image) = Image::load_from_path(&path)
                                    {
                                        state.evict_previews_if_over(255);
                                        state.previews.insert(uri.clone(), image);
                                    }
                                    updated_thumb_uris.push(uri);
                                }
                                Message::Exit => state.thumbnails = None,
                                _ => {}
                            }
                        }
                        Task::Open => {
                            if event.generation != state.open_generation {
                                continue;
                            }
                            match event.value {
                                Message::Progress { current, total } => {
                                    w.set_import_download_total_known(total > 0);
                                    if total > 0 {
                                        w.set_import_download_progress(
                                            (current as f32 / total as f32).clamp(0.0, 1.0),
                                        );
                                        w.set_import_download_details(
                                            format!(
                                                "{} / {}",
                                                format_size(current),
                                                format_size(total)
                                            )
                                            .into(),
                                        );
                                    } else {
                                        w.set_import_download_details(format_size(current).into());
                                    }
                                }
                                Message::Original(path) => {
                                    let (name, is_video) =
                                        state.opening_item.take().unwrap_or_else(|| {
                                            let n = path
                                                .file_name()
                                                .map(|f| f.to_string_lossy().into_owned())
                                                .unwrap_or_default();
                                            (n, false)
                                        });
                                    w.set_import_opening(false);
                                    w.set_import_open_status("".into());
                                    open_ready = Some((path, name, is_video));
                                }
                                Message::Error(error) => {
                                    state.opening_item = None;
                                    w.set_import_opening(false);
                                    w.set_import_open_status(error.into());
                                }
                                Message::Exit => {
                                    state.opening = None;
                                    if w.get_import_opening() {
                                        w.set_import_opening(false);
                                    }
                                }
                                _ => {}
                            }
                        }
                        Task::Import => {
                            if event.generation != state.import_generation {
                                continue;
                            }
                            match event.value {
                                Message::ImportProgress {
                                    index,
                                    total_files,
                                    file_name,
                                    file_current,
                                    file_total,
                                } => {
                                    w.set_import_file_index(index as i32);
                                    w.set_import_file_total(total_files as i32);
                                    w.set_import_current_name(file_name.into());
                                    let file_frac = if file_total > 0 {
                                        (file_current as f32 / file_total as f32).clamp(0.0, 1.0)
                                    } else {
                                        0.0
                                    };
                                    let overall = ((index.saturating_sub(1) as f32) + file_frac)
                                        / (total_files.max(1) as f32);
                                    w.set_import_progress(overall.clamp(0.0, 1.0));
                                    if file_total > 0 {
                                        w.set_import_details(
                                            format!(
                                                "{} / {}",
                                                format_size(file_current),
                                                format_size(file_total)
                                            )
                                            .into(),
                                        );
                                    } else {
                                        w.set_import_details(format_size(file_current).into());
                                    }
                                }
                                Message::ImportConflict(prompt) => {
                                    w.set_import_conflict_file_name(prompt.file_name.into());
                                    w.set_import_conflict_target_path(prompt.target_path.into());
                                    w.set_import_conflict_renamed_name(prompt.renamed_name.into());
                                    w.set_import_conflict_sizes(
                                        format!(
                                            "Existing: {}  ·  Incoming: {}",
                                            format_size(prompt.existing_size),
                                            format_size(prompt.incoming_size)
                                        )
                                        .into(),
                                    );
                                    w.set_import_conflict_remaining(prompt.remaining_count as i32);
                                    w.set_import_conflict_remember(false);
                                    w.set_import_conflict_open(true);
                                }
                                Message::ImportFinished(summary) => {
                                    state.importing = None;
                                    state.conflict_gate = None;
                                    state.last_summary_dest = Some(summary.destination.clone());
                                    w.set_import_running(false);
                                    w.set_import_conflict_open(false);
                                    w.set_import_summary_cancelled(summary.cancelled);
                                    w.set_import_summary_destination(
                                        summary.destination.to_string_lossy().as_ref().into(),
                                    );
                                    w.set_import_summary_copied(summary.copied as i32);
                                    w.set_import_summary_renamed(summary.renamed as i32);
                                    w.set_import_summary_skipped(summary.skipped as i32);
                                    w.set_import_summary_failed(summary.failed as i32);
                                    w.set_import_summary_error(
                                        summary.first_error.unwrap_or_default().into(),
                                    );
                                    w.set_import_summary_open(true);
                                }
                                Message::Error(error) => {
                                    state.importing = None;
                                    state.conflict_gate = None;
                                    w.set_import_running(false);
                                    w.set_import_conflict_open(false);
                                    w.set_import_media_error(error.into());
                                }
                                Message::Exit => {
                                    state.importing = None;
                                    state.conflict_gate = None;
                                    if w.get_import_running() {
                                        w.set_import_running(false);
                                        w.set_import_conflict_open(false);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                if pending_items_dirty
                    && (last_scan_refilter.elapsed() >= Duration::from_millis(300)
                        || state.visible.is_empty())
                {
                    state.refilter();
                    pending_items_dirty = false;
                    last_scan_refilter = std::time::Instant::now();
                    needs_render = true;
                }
                if needs_render {
                    render_grid(&w, &state);
                } else if !updated_thumb_uris.is_empty() {
                    for uri in &updated_thumb_uris {
                        browser::update_thumbnail_cell(&w, &state, uri);
                    }
                }
                if needs_thumbs {
                    request_page_thumbnails(&w, &mut state);
                }
            }

            if let Some((path, name, is_video)) = open_ready {
                on_open_preview(&w, path, name, is_video);
            }
        });
    }

    Controller {
        _poll_timer: poll_timer,
        _discovery_timer: discovery_timer,
    }
}
