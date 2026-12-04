mod convert;
mod duplicates;
mod file_actions;
mod import;
mod library;
mod organize;
mod settings;
mod state;
mod updates;
mod viewer;

use library::{catalog, selection, sorting};
use state::State;
use viewer::video;

use crate::media;
use slint::ComponentHandle;
use std::{path::PathBuf, rc::Rc, time::Duration};

pub(super) const PAGE_HOME: i32 = 0;
pub(super) const PAGE_LIBRARY: i32 = 1;
pub(super) const PAGE_IMPORT_DEVICES: i32 = 2;
pub(super) const PAGE_IMPORT_BROWSER: i32 = 3;
pub(super) const PAGE_CONVERT: i32 = 4;

slint::include_modules!();

pub(super) fn poll_channel_25ms<T: 'static>(
    weak: slint::Weak<AppWindow>,
    rx: std::sync::mpsc::Receiver<T>,
    done: impl FnOnce(AppWindow, T) + 'static,
) {
    poll_channel(weak, rx, Duration::from_millis(25), done);
}

pub(super) fn poll_channel<T: 'static>(
    weak: slint::Weak<AppWindow>,
    rx: std::sync::mpsc::Receiver<T>,
    interval: Duration,
    done: impl FnOnce(AppWindow, T) + 'static,
) {
    slint::Timer::single_shot(interval, move || match rx.try_recv() {
        Ok(value) => {
            if let Some(window) = weak.upgrade() {
                done(window, value);
            }
        }
        Err(std::sync::mpsc::TryRecvError::Empty) => poll_channel(weak, rx, interval, done),
        Err(_) => {}
    });
}

pub fn default_exif_decoder() -> media::ExifDecoder {
    settings::Settings::load(&crate::paths::settings_path())
        .map(|s| s.default_exif_decoder())
        .unwrap_or(media::ExifDecoder::Auto)
}

pub fn default_scan_filter() -> media::ScanFilter {
    settings::Settings::load(&crate::paths::settings_path())
        .map(|s| s.scan_filter)
        .unwrap_or_default()
}

pub fn run(
    directory: Option<PathBuf>,
    folder_recursive: bool,
    cli_exif_decoder: Option<media::ExifDecoder>,
    cli_scan_filter: Option<media::ScanFilter>,
    cache_bytes: usize,
) -> Result<(), slint::PlatformError> {
    slint::BackendSelector::new()
        .renderer_name("femtovg".into())
        .require_opengl()
        .select()?;
    let window = AppWindow::new()?;
    window.set_is_macos(cfg!(target_os = "macos"));
    window.set_app_version(crate::VERSION.into());
    let player = match video::Player::new(&window) {
        Ok(player) => Some(Rc::new(player)),
        Err(error) => {
            window.set_video_error(error.into());
            None
        }
    };
    if let Some(player) = &player {
        let p = player.clone();
        window.on_video_pause(move |v| p.pause(v));
        let p = player.clone();
        window.on_video_seek(move |v| p.seek(v));
        let p = player.clone();
        window.on_video_set_volume(move |v| p.volume(v));
        let p = player.clone();
        window.on_video_mute(move |v| p.mute(v));
        let p = player.clone();
        window.on_video_frame_step(move |forward| p.frame_step(forward));
        let p = player.clone();
        window.on_video_rotate(move |turns| p.rotate(turns));
    }
    {
        let weak = window.as_weak();
        window.on_toggle_fullscreen(move || {
            if let Some(window) = weak.upgrade() {
                window
                    .window()
                    .set_fullscreen(!window.window().is_fullscreen());
            }
        });
        let weak = window.as_weak();
        window.on_viewer_escape(move || {
            if let Some(window) = weak.upgrade() {
                if window.window().is_fullscreen() {
                    window.window().set_fullscreen(false);
                } else {
                    window.invoke_close_photo();
                }
            }
        });
    }
    let state = std::sync::Arc::new(std::sync::Mutex::new(State {
        cli_exif_decoder,
        exif_decoder: cli_exif_decoder.unwrap_or(media::ExifDecoder::Auto),
        cli_scan_filter,
        scan_filter: cli_scan_filter.unwrap_or_default(),
        ..State::default()
    }));
    let viewer = Rc::new(viewer::Viewer::new(&window, cache_bytes));
    let _features = library::install(&window, state.clone(), viewer.clone(), player.clone());
    let _import = {
        let preview_state = state.clone();
        let preview_viewer = viewer.clone();
        let preview_player = player.clone();
        let folder_state = state.clone();
        import::install(
            &window,
            state.clone(),
            move |window, path, title, is_video| {
                viewer::open_device_preview(
                    window,
                    &preview_state,
                    &preview_viewer,
                    preview_player.clone(),
                    path,
                    title,
                    is_video,
                );
            },
            move |window, dest| {
                folder_state.lock().unwrap().recursive = folder_recursive;
                window.set_active_page(PAGE_LIBRARY);
                library::start_scan(window, dest, folder_state.clone());
            },
        )
    };
    updates::wire(&window, state.clone());
    {
        let weak = window.as_weak();
        let state = state.clone();
        let viewer = viewer.clone();
        let player = player.clone();
        window.on_jump_item(move |last| {
            let Some(window) = weak.upgrade() else { return };
            if window.get_viewer_from_import() {
                return;
            }
            let length = state.lock().unwrap().entries.len();
            if length == 0 {
                return;
            }
            select(
                &window,
                &state,
                &viewer,
                player.as_deref(),
                if last { length as i32 - 1 } else { 0 },
            );
        });
    }
    {
        let weak = window.as_weak();
        let state = state.clone();
        window.on_sort_library(move |index| {
            let Some(column) = sorting::Column::from_index(index) else {
                return;
            };
            let Some(window) = weak.upgrade() else {
                return;
            };
            if window.get_busy() || window.get_viewer_open() || window.get_duplicate_mode() {
                return;
            }
            let mut state = state.lock().unwrap();
            let selected = usize::try_from(window.get_library_selection())
                .ok()
                .and_then(|i| state.entries.get(i))
                .map(|entry| entry.path.clone());
            state.descending = state.sort_column.index() == index && !state.descending;
            state.sort_column = column;
            let descending = state.descending;
            state::sort_entries(&mut state, column, descending);
            state.selected =
                selected.and_then(|path| state.entries.iter().position(|entry| entry.path == path));
            window.set_library_selection(state.selected.map_or(-1, |i| i as i32));
            window.set_sort_column(index);
            window.set_sort_descending(descending);
            window.set_group_mode(0);
            show_rows(&window, &mut state);
        });
    }
    {
        let weak = window.as_weak();
        let state = state.clone();
        window.on_select_sort_column(move |index| {
            let Some(column) = sorting::Column::from_index(index) else {
                return;
            };
            let Some(window) = weak.upgrade() else {
                return;
            };
            if window.get_busy() || window.get_viewer_open() || window.get_duplicate_mode() {
                return;
            }
            let mut state = state.lock().unwrap();
            let selected = usize::try_from(window.get_library_selection())
                .ok()
                .and_then(|i| state.entries.get(i))
                .map(|entry| entry.path.clone());
            state.sort_column = column;
            let descending = state.descending;
            state::sort_entries(&mut state, column, descending);
            state.selected =
                selected.and_then(|path| state.entries.iter().position(|entry| entry.path == path));
            window.set_library_selection(state.selected.map_or(-1, |i| i as i32));
            window.set_sort_column(index);
            if !matches!(column, sorting::Column::Date) {
                window.set_group_mode(0);
            }
            show_rows(&window, &mut state);
        });
    }
    {
        let weak = window.as_weak();
        let state = state.clone();
        window.on_toggle_sort_direction(move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            if window.get_busy() || window.get_viewer_open() || window.get_duplicate_mode() {
                return;
            }
            let mut state = state.lock().unwrap();
            let selected = usize::try_from(window.get_library_selection())
                .ok()
                .and_then(|i| state.entries.get(i))
                .map(|entry| entry.path.clone());
            state.descending = !state.descending;
            let column = state.sort_column;
            let descending = state.descending;
            state::sort_entries(&mut state, column, descending);
            state.selected =
                selected.and_then(|path| state.entries.iter().position(|entry| entry.path == path));
            window.set_library_selection(state.selected.map_or(-1, |i| i as i32));
            window.set_sort_descending(descending);
            show_rows(&window, &mut state);
        });
    }

    {
        let weak = window.as_weak();
        let state = state.clone();
        let viewer = viewer.clone();
        let player = player.clone();
        window.on_open_photo(move |index| {
            if let Some(window) = weak.upgrade() {
                select(&window, &state, &viewer, player.as_deref(), index);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = state.clone();
        let viewer = viewer.clone();
        let player = player.clone();
        window.on_navigate(move |delta| {
            let Some(window) = weak.upgrade() else { return };
            if window.get_viewer_from_import() {
                return;
            }
            let index = state.lock().unwrap().selected.map(|i| i as i32 + delta);
            if let Some(index) = index {
                select(&window, &state, &viewer, player.as_deref(), index);
            }
        });
    }
    {
        let weak = window.as_weak();
        let state = state.clone();
        let viewer = viewer.clone();
        window.on_set_full_quality(move |full| {
            if let Some(window) = weak.upgrade() {
                window.set_full_quality(full);
                let state = state.lock().unwrap();
                if window.get_viewer_from_import() {
                    if let Some(entry) = state.preview_entry.as_ref().filter(|e| !e.video) {
                        viewer.open(&window, entry, vec![], full);
                    }
                    return;
                }
                if let Some(entry) = state
                    .active
                    .as_ref()
                    .and_then(|p| state.all.iter().find(|e| &e.path == p))
                    .filter(|e| !e.video)
                {
                    let index = state.selected.unwrap_or(0);
                    viewer.open(
                        &window,
                        entry,
                        viewer::neighbors(&state.entries, index, false),
                        full,
                    );
                }
            }
        });
    }
    {
        let weak = window.as_weak();
        let viewer = viewer.clone();
        let player = player.clone();
        let state = state.clone();
        window.on_close_photo(move || {
            viewer.cancel();
            if let Some(player) = &player {
                player.stop();
            }
            if let Some(window) = weak.upgrade() {
                let from_import = window.get_viewer_from_import();
                window.window().set_fullscreen(false);
                window.set_slideshow(false);
                window.set_viewer_open(false);
                window.set_viewer_from_import(false);
                window.set_photo(Default::default());
                window.set_video_texture(Default::default());
                window.set_photo_loading(false);
                if from_import {
                    let mut state = state.lock().unwrap();
                    state.preview_entry = None;
                    state.preview_generation = state.preview_generation.wrapping_add(1);
                    drop(state);
                    if window.get_active_page() == PAGE_CONVERT {
                        window.invoke_focus_convert();
                    } else {
                        window.invoke_focus_import_browser();
                    }
                } else {
                    {
                        let mut state = state.lock().unwrap();
                        state.active = None;
                        if state.library_dirty {
                            state.library_dirty = false;
                            library::project(&window, &mut state);
                        } else {
                            // Viewer filmstrip browsing may have evicted grid thumbnails;
                            // re-request any missing visible tiles now that the grid is back.
                            library::projection::request_visible(&mut state);
                        }
                    }
                    if window.get_active_page() == PAGE_LIBRARY {
                        window.invoke_focus_library();
                    }
                }
            }
        });
    }
    let weak = window.as_weak();
    let picker_state = state.clone();
    let picker_viewer = viewer.clone();
    let picker_player = player.clone();
    window.on_choose_folder(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if window.get_busy() {
            return;
        }
        picker_viewer.cancel();
        if let Some(player) = &picker_player {
            player.stop();
        }
        window.set_video_texture(Default::default());
        window.window().set_fullscreen(false);
        window.set_viewer_open(false);
        window.set_viewer_from_import(false);
        let state = picker_state.clone();
        window.set_scan_completed(0);
        window.set_scan_total(-1);
        window.set_busy(true);
        window.set_status("Selecting folder…".into());
        let weak = weak.clone();
        std::thread::spawn(move || {
            let result = file_actions::choose_folder();
            let _ = weak.upgrade_in_event_loop(move |window| match result {
                Ok(Some(directory)) => {
                    state.lock().unwrap().recursive = folder_recursive;
                    window.set_active_page(PAGE_LIBRARY);
                    library::start_scan(&window, directory, state.clone());
                }
                Ok(None) => {
                    window.set_busy(false);
                    window.set_status("Cancelled".into());
                }
                Err(error) => {
                    window.set_busy(false);
                    window.set_status(error.into());
                }
            });
        });
    });
    if let Some(path) = directory {
        window.set_active_page(PAGE_LIBRARY);
        let path = crate::paths::canonicalize(&path).unwrap_or(path);
        if path.is_file() {
            state.lock().unwrap().pending_open = Some(path.clone());
            state.lock().unwrap().recursive = false;
            library::start_scan(
                &window,
                path.parent()
                    .unwrap_or(std::path::Path::new("."))
                    .to_owned(),
                state.clone(),
            );
        } else {
            state.lock().unwrap().recursive = folder_recursive;
            library::start_scan(&window, path, state.clone());
        }
    } else {
        window.set_active_page(PAGE_HOME);
        let weak = window.as_weak();
        slint::Timer::single_shot(std::time::Duration::ZERO, move || {
            if let Some(window) = weak.upgrade() {
                window.invoke_focus_home();
            }
        });
    }
    let result = window.run();
    updates::shutdown();
    crate::media::metadata::exiftool::shutdown_stay_open();
    if let Some(player) = &player {
        player.stop();
    }
    result
}

fn show_rows(window: &AppWindow, state: &mut State) {
    library::models(window, state);
}

fn select(
    window: &AppWindow,
    state: &std::sync::Mutex<State>,
    viewer: &viewer::Viewer,
    player: Option<&video::Player>,
    index: i32,
) {
    let mut state = state.lock().unwrap();
    if index < 0 || index as usize >= state.entries.len() {
        return;
    }
    let index = index as usize;
    let backwards = state.selected.is_some_and(|previous| index < previous);
    state.selected = Some(index);
    window.set_library_selection(index as i32);
    let entry = state.entries[index].clone();
    state.active = Some(entry.path.clone());
    library::selection(window, &mut state, &entry);
    viewer.cancel();
    if let Some(player) = player {
        player.stop();
    }
    window.set_viewer_from_import(false);
    window.set_is_video(entry.video);
    window.set_viewer_open(true);
    window.set_photo(Default::default());
    window.set_photo_width(0.0);
    window.set_photo_height(0.0);
    window.set_photo_original_width(0.0);
    window.set_photo_full(false);
    window.set_photo_title(
        entry
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .as_ref()
            .into(),
    );
    window.set_photo_position(format!("{} / {}", index + 1, state.entries.len()).into());
    window.set_can_previous(index > 0);
    window.set_can_next(index + 1 < state.entries.len());
    window.set_photo_revision(window.get_photo_revision().wrapping_add(1));
    // Both pages persist: focus cannot be cleared by destroying the outgoing page.
    window.invoke_focus_viewer();
    if entry.video {
        if let Some(player) = player {
            player.open(window, &entry.path);
        }
        return;
    }
    window.set_video_texture(Default::default());
    viewer.open(
        window,
        &entry,
        viewer::neighbors(&state.entries, index, backwards),
        window.get_full_quality(),
    );
}
