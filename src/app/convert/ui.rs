//! Slint UI wiring for the Convert & Compress page (`PAGE_CONVERT`).
use super::{
    compare::{
        CompareController, CompareMessage, VideoClipState, cleanup_stale_preview_dir,
        clip_length_from_index, sample_file_name,
    },
    plan::{ConvertPlan, build_plan},
    runner::{
        ConvertConcurrency, ConvertConflictAction, ConvertConflictGate, ConvertConflictReply,
        ConvertEvent, ConvertSummary, run_batch,
    },
};
use crate::app::{
    AppWindow, ConvertPresetItem, ConvertRecentFolder, PAGE_CONVERT, PAGE_LIBRARY, State,
    file_actions,
    library::{
        LibraryCtx,
        actions::notice,
        filter::refresh_filter_options,
        projection::project_with_selection,
        watcher::{SuppressGuard, UndoAction, WATCH_SUPPRESS_TTL},
    },
    state::remove_paths_from_state,
    viewer,
};
use crate::media::{
    ImageEntry,
    encode::{
        AudioMode, CollisionPolicy, JpegSubsampling, OutputConfig, OutputMode, PairConvertMode,
        PhotoConfig, PhotoFormat, ResizeMode, SpeedPreset, VideoCodec, VideoConfig, VideoContainer,
        VideoFpsCap, VideoResolutionCap, format_bytes, format_savings,
        presets::{ConvertPresetStore, PresetKind, SavedPreset, presets_path},
        video,
    },
};
use slint::{ComponentHandle, Image, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::{
    cell::RefCell,
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

pub(crate) struct ConvertRuntime {
    selected_paths: Vec<PathBuf>,
    photo_samples: Vec<PathBuf>,
    video_samples: Vec<PathBuf>,
    photo_sample_idx: usize,
    video_sample_idx: usize,
    store: ConvertPresetStore,
    store_dirty: bool,
    presets_list: Vec<SavedPreset>,
    encoder_names: Vec<String>,
    video_caps_probing: bool,
    pending_encoder_name: Option<String>,
    last_video_codec: VideoCodec,
    last_video_use_hw: bool,
    plan: ConvertPlan,
    compare: CompareController,
    cancel: Arc<AtomicBool>,
    conflict_gate: Arc<ConvertConflictGate>,
    run_rx: Option<mpsc::Receiver<ConvertEvent>>,
    last_summary_dest: Option<PathBuf>,
    /// Tracks previous output mode to auto-enable `skip_if_larger` when switching to in-place.
    last_output_mode: OutputMode,
    /// True once the active video sample's initial duration & start frame have loaded.
    video_sample_loaded: bool,
    /// Timestamp currently displayed on the left video original pane.
    start_frame_at: Option<f32>,
    /// Timestamp of an in-flight start-frame scrub request (if any).
    in_flight_start_frame: Option<f32>,
    /// Latest queued scrub timestamp coalesced while another start-frame extract is running.
    pending_scrub_ts: Option<f32>,
    debounce_timer: Timer,
    config_save_timer: Timer,
    clip_scrub_timer: Timer,
    poll_timer: Timer,
}

impl Default for ConvertRuntime {
    fn default() -> Self {
        let store = ConvertPresetStore::load(&presets_path()).unwrap_or_default();
        let presets_list = store.all_presets();
        let last_output_mode = store.last_output.mode;
        let last_video_codec = store.last_video.codec;
        let last_video_use_hw = store.last_video.use_hardware;
        Self {
            selected_paths: Vec::new(),
            photo_samples: Vec::new(),
            video_samples: Vec::new(),
            photo_sample_idx: 0,
            video_sample_idx: 0,
            store,
            store_dirty: false,
            presets_list,
            encoder_names: vec![String::new()],
            video_caps_probing: false,
            pending_encoder_name: None,
            last_video_codec,
            last_video_use_hw,
            plan: ConvertPlan::default(),
            compare: CompareController::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            conflict_gate: ConvertConflictGate::new(),
            run_rx: None,
            last_summary_dest: None,
            last_output_mode,
            video_sample_loaded: false,
            start_frame_at: None,
            in_flight_start_frame: None,
            pending_scrub_ts: None,
            debounce_timer: Timer::default(),
            config_save_timer: Timer::default(),
            clip_scrub_timer: Timer::default(),
            poll_timer: Timer::default(),
        }
    }
}

pub(crate) fn wire(w: &AppWindow, ctx: &LibraryCtx) {
    super::journal::reconcile_on_startup();
    cleanup_stale_preview_dir();

    let rt = Rc::new(RefCell::new(ConvertRuntime::default()));

    // Open Convert workspace from Select Mode
    {
        let weak = w.as_weak();
        let state = ctx.state.clone();
        let rt = rt.clone();
        let viewer = ctx.viewer.clone();
        let player = ctx.player.clone();
        w.on_open_convert(move || {
            let Some(w) = weak.upgrade() else { return };
            let paths = {
                let s = state.lock().unwrap();
                s.entries
                    .iter()
                    .filter(|e| s.selection.selected.contains(&e.path))
                    .map(|e| e.path.clone())
                    .collect::<Vec<_>>()
            };
            if paths.is_empty() {
                return;
            }
            open_convert_with_paths(&w, &state, &rt, &viewer, player.as_deref(), paths);
        });
    }

    // Open Convert workspace for a single item from context menu
    {
        let weak = w.as_weak();
        let state = ctx.state.clone();
        let rt = rt.clone();
        let viewer = ctx.viewer.clone();
        let player = ctx.player.clone();
        w.on_context_convert(move |path| {
            let Some(w) = weak.upgrade() else { return };
            let resolved = {
                let s = state.lock().unwrap();
                crate::app::state::resolve_entry_by_path(&s, path.as_str()).map(|e| e.path.clone())
            };
            if let Some(p) = resolved {
                open_convert_with_paths(&w, &state, &rt, &viewer, player.as_deref(), vec![p]);
            }
        });
    }

    // Back / Close Convert workspace
    {
        let weak = w.as_weak();
        let rt = rt.clone();
        w.on_convert_close(move || {
            let Some(w) = weak.upgrade() else { return };
            if w.get_convert_phase() == 2 || w.get_convert_phase() == 3 {
                return;
            }
            {
                let mut r = rt.borrow_mut();
                r.compare.cancel();
                r.compare.cleanup_preview_files();
                r.debounce_timer.stop();
                r.config_save_timer.stop();
                r.clip_scrub_timer.stop();
                r.poll_timer.stop();
                r.video_sample_loaded = false;
                r.start_frame_at = None;
                r.in_flight_start_frame = None;
                r.pending_scrub_ts = None;
                if r.store_dirty {
                    let _ = r.store.save(&presets_path());
                    r.store_dirty = false;
                }
            }
            w.set_convert_phase(0);
            w.set_convert_orig_image(Default::default());
            w.set_convert_conv_image(Default::default());
            w.set_active_page(PAGE_LIBRARY);
            w.invoke_focus_library();
        });
    }

    // Settings / config changed
    {
        let weak = w.as_weak();
        let state = ctx.state.clone();
        let rt = rt.clone();
        w.on_convert_config_changed(move || {
            let Some(w) = weak.upgrade() else { return };
            on_config_changed(&w, &state, &rt);
        });
    }

    // Media tab switched (0 = Photos, 1 = Videos)
    {
        let weak = w.as_weak();
        let state = ctx.state.clone();
        let rt = rt.clone();
        w.on_convert_switch_tab(move |tab| {
            let Some(w) = weak.upgrade() else { return };
            w.set_convert_media_tab(tab);
            let parallel = state.lock().unwrap().settings.convert_parallel.clone();
            crate::app::settings::sync_convert_active_parallel_ui(&w, &parallel);
            load_active_sample(&w, &state, &rt, true);
        });
    }

    // Sample switcher Prev / Next
    {
        let weak = w.as_weak();
        let state = ctx.state.clone();
        let rt = rt.clone();
        w.on_convert_prev_sample(move || {
            let Some(w) = weak.upgrade() else { return };
            {
                let mut r = rt.borrow_mut();
                if w.get_convert_media_tab() == 0 && !r.photo_samples.is_empty() {
                    r.photo_sample_idx = r.photo_sample_idx.saturating_sub(1);
                } else if w.get_convert_media_tab() == 1 && !r.video_samples.is_empty() {
                    r.video_sample_idx = r.video_sample_idx.saturating_sub(1);
                }
            }
            load_active_sample(&w, &state, &rt, true);
        });
    }
    {
        let weak = w.as_weak();
        let state = ctx.state.clone();
        let rt = rt.clone();
        w.on_convert_next_sample(move || {
            let Some(w) = weak.upgrade() else { return };
            {
                let mut r = rt.borrow_mut();
                if w.get_convert_media_tab() == 0 && r.photo_sample_idx + 1 < r.photo_samples.len()
                {
                    r.photo_sample_idx += 1;
                } else if w.get_convert_media_tab() == 1
                    && r.video_sample_idx + 1 < r.video_samples.len()
                {
                    r.video_sample_idx += 1;
                }
            }
            load_active_sample(&w, &state, &rt, true);
        });
    }

    // Explicit Test Convert / Test Clip
    {
        let weak = w.as_weak();
        let state = ctx.state.clone();
        let rt = rt.clone();
        w.on_convert_run_test(move || {
            let Some(w) = weak.upgrade() else { return };
            trigger_compare_now(&w, &state, &rt);
        });
    }

    // Video clip start / length changed -> mark stale & live-scrub original frame on the left
    {
        let weak = w.as_weak();
        let state = ctx.state.clone();
        let rt = rt.clone();
        w.on_convert_clip_changed(move || {
            let Some(w) = weak.upgrade() else { return };
            let clip_start = clamped_clip_start(&w);
            let mut should_start_timer = false;
            {
                let mut r = rt.borrow_mut();
                // Wait for the sample's initial frame + duration load to finish before scrubbing.
                if !r.video_sample_loaded {
                    return;
                }
                r.compare.clear_video_clip();
                if r.in_flight_start_frame.is_some() {
                    // Keep the in-flight scrub running and coalesce intermediate pointer moves
                    // into `pending_scrub_ts` so continuous dragging updates smoothly.
                    r.pending_scrub_ts = Some(clip_start);
                } else {
                    r.compare.cancel();
                    w.set_convert_compare_loading(false);
                    if r.start_frame_at
                        .is_none_or(|shown| (shown - clip_start).abs() > 0.005)
                    {
                        r.pending_scrub_ts = Some(clip_start);
                        should_start_timer = !r.clip_scrub_timer.running();
                    } else {
                        r.clip_scrub_timer.stop();
                        r.pending_scrub_ts = None;
                    }
                }
            }
            w.set_convert_compare_stale(true);
            w.set_convert_clip_ready(false);

            if should_start_timer {
                let weak_cb = w.as_weak();
                let state_cb = state.clone();
                let rt_cb = rt.clone();
                rt.borrow().clip_scrub_timer.start(
                    TimerMode::SingleShot,
                    Duration::from_millis(60),
                    move || {
                        if let Some(w) = weak_cb.upgrade() {
                            let target_ts = rt_cb
                                .borrow_mut()
                                .pending_scrub_ts
                                .take()
                                .unwrap_or_else(|| clamped_clip_start(&w));
                            preview_active_video_start_frame_at(&w, &state_cb, &rt_cb, target_ts);
                        }
                    },
                );
            }
        });
    }
    {
        let weak = w.as_weak();
        let state = ctx.state.clone();
        let rt = rt.clone();
        w.on_convert_clip_released(move || {
            let Some(w) = weak.upgrade() else { return };
            let clip_start = clamped_clip_start(&w);
            let should_extract = {
                let mut r = rt.borrow_mut();
                if !r.video_sample_loaded {
                    return;
                }
                r.clip_scrub_timer.stop();
                r.pending_scrub_ts = None;
                let already_shown = r
                    .start_frame_at
                    .is_some_and(|shown| (shown - clip_start).abs() <= 0.005);
                let already_in_flight = r
                    .in_flight_start_frame
                    .is_some_and(|req| (req - clip_start).abs() <= 0.005);
                !already_shown && !already_in_flight
            };
            if should_extract {
                preview_active_video_start_frame_at(&w, &state, &rt, clip_start);
            }
        });
    }

    // Scrubbing inspect-offset within an already-encoded test clip
    {
        let weak = w.as_weak();
        let rt = rt.clone();
        w.on_convert_inspect_frame_changed(move |offset| {
            let Some(w) = weak.upgrade() else { return };
            let mut r = rt.borrow_mut();
            r.clip_scrub_timer.stop();
            r.in_flight_start_frame = None;
            r.pending_scrub_ts = None;
            if r.compare.last_video_clip.is_some() {
                w.set_convert_compare_loading(true);
                r.compare.scrub_video_frame(f64::from(offset));
            }
        });
    }

    // Play the encoded test clip in Ibis's video player
    {
        let weak = w.as_weak();
        let state = ctx.state.clone();
        let viewer = ctx.viewer.clone();
        let player = ctx.player.clone();
        let rt = rt.clone();
        w.on_convert_play_clip(move || {
            let Some(w) = weak.upgrade() else { return };
            let clip_info = rt.borrow().compare.last_video_clip.clone();
            if let Some(clip) = clip_info
                && clip.clip_path.is_file()
            {
                let title = format!("Test clip · {}", sample_file_name(&clip.source_path));
                viewer::open_device_preview(
                    &w,
                    &state,
                    &viewer,
                    player.clone(),
                    clip.clip_path,
                    title,
                    true,
                );
            }
        });
    }

    // Choose destination folder
    {
        let weak = w.as_weak();
        let state = ctx.state.clone();
        let rt = rt.clone();
        w.on_convert_choose_destination(move || {
            let Some(w) = weak.upgrade() else { return };
            let initial = {
                let dest = w.get_convert_destination();
                if !dest.is_empty() {
                    PathBuf::from(dest.as_str())
                } else {
                    PathBuf::from(w.get_folder().as_str())
                }
            };
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let mut dialog = rfd::FileDialog::new().set_title("Choose output folder");
                if initial.is_dir() {
                    dialog = dialog.set_directory(&initial);
                }
                let _ = tx.send(dialog.pick_folder());
            });
            let state = state.clone();
            let rt = rt.clone();
            crate::app::poll_channel_25ms(weak.clone(), rx, move |w, picked| {
                if let Some(dir) = picked {
                    {
                        let mut r = rt.borrow_mut();
                        r.store.last_output.destination = dir.clone();
                        r.store.record_recent_destination(dir.clone());
                        let _ = r.store.save(&presets_path());
                        sync_recent_destinations(&w, &r.store.recent_destinations);
                    }
                    w.set_convert_destination(dir.to_string_lossy().as_ref().into());
                    rebuild_plan_ui(&w, &state, &rt, true);
                }
            });
        });
    }

    // Select a recent destination folder chip
    {
        let weak = w.as_weak();
        let state = ctx.state.clone();
        let rt = rt.clone();
        w.on_convert_select_destination(move |path| {
            let Some(w) = weak.upgrade() else { return };
            let dir = PathBuf::from(path.as_str());
            {
                let mut r = rt.borrow_mut();
                r.store.last_output.destination = dir.clone();
                r.store.record_recent_destination(dir);
                let _ = r.store.save(&presets_path());
                sync_recent_destinations(&w, &r.store.recent_destinations);
            }
            w.set_convert_destination(path);
            rebuild_plan_ui(&w, &state, &rt, true);
        });
    }

    // Preset selected
    {
        let weak = w.as_weak();
        let state = ctx.state.clone();
        let rt = rt.clone();
        w.on_convert_select_preset(move |idx| {
            let Some(w) = weak.upgrade() else { return };
            let preset = {
                let r = rt.borrow();
                usize::try_from(idx)
                    .ok()
                    .and_then(|i| r.presets_list.get(i).cloned())
            };
            if let Some(preset) = preset {
                w.set_convert_preset_index(idx);
                w.set_convert_preset_deletable(!preset.builtin);
                match preset.kind {
                    PresetKind::Photo => apply_photo_config_to_ui(&w, &preset.photo),
                    PresetKind::Video => apply_video_config_to_ui(&w, &preset.video, &state, &rt),
                    PresetKind::Both => {
                        apply_photo_config_to_ui(&w, &preset.photo);
                        apply_video_config_to_ui(&w, &preset.video, &state, &rt);
                    }
                }
                on_config_changed(&w, &state, &rt);
            }
        });
    }

    // Save current settings as a named user preset
    {
        let weak = w.as_weak();
        let rt = rt.clone();
        w.on_convert_save_preset(move |name| {
            let Some(w) = weak.upgrade() else { return };
            let photo = read_photo_config(&w);
            let video = read_video_config(&w, &rt);
            let kind = match (
                w.get_convert_photo_count() > 0,
                w.get_convert_video_count() > 0,
            ) {
                (true, true) => PresetKind::Both,
                (false, true) => PresetKind::Video,
                _ => PresetKind::Photo,
            };
            let mut r = rt.borrow_mut();
            match r
                .store
                .upsert_user_preset(name.as_str(), kind, photo, video)
            {
                Ok(saved_id) => {
                    if let Err(err) = r.store.save(&presets_path()) {
                        w.set_convert_preset_status(format!("Could not save: {err}").into());
                        return;
                    }
                    r.presets_list = r.store.all_presets();
                    let new_idx = r
                        .presets_list
                        .iter()
                        .position(|p| p.id == saved_id)
                        .unwrap_or(0) as i32;
                    sync_presets_ui(&w, &r.presets_list, new_idx);
                    w.set_convert_preset_status("Saved preset".into());
                }
                Err(err) => {
                    w.set_convert_preset_status(err.into());
                }
            }
        });
    }

    // Delete selected user preset
    {
        let weak = w.as_weak();
        let rt = rt.clone();
        w.on_convert_delete_preset(move || {
            let Some(w) = weak.upgrade() else { return };
            let idx = w.get_convert_preset_index();
            let mut r = rt.borrow_mut();
            let Some(preset) = usize::try_from(idx)
                .ok()
                .and_then(|i| r.presets_list.get(i))
                .cloned()
            else {
                return;
            };
            if preset.builtin {
                return;
            }
            if r.store.delete_user_preset(&preset.id) {
                let _ = r.store.save(&presets_path());
                r.presets_list = r.store.all_presets();
                sync_presets_ui(&w, &r.presets_list, -1);
                w.set_convert_preset_status("Deleted preset".into());
            }
        });
    }

    // Start Convert (shows confirm dialog if permanent immediate delete is selected)
    {
        let weak = w.as_weak();
        let state = ctx.state.clone();
        let rt = rt.clone();
        let ctx_op = ctx.operation.clone();
        let ctx_sup = ctx.suppressor.clone();
        let ctx_undo = ctx.undo.clone();
        let ctx_player = ctx.player.clone();
        let ctx_viewer = ctx.viewer.clone();
        w.on_convert_start(move || {
            let Some(w) = weak.upgrade() else { return };
            if ctx_op.get() {
                return;
            }
            let output_cfg = read_output_config(&w);
            if output_cfg.mode == OutputMode::SaveToFolder
                && output_cfg.destination.as_os_str().is_empty()
            {
                w.set_convert_plan_warning("Choose a destination folder first.".into());
                return;
            }
            rebuild_plan_ui(&w, &state, &rt, false);
            let actionable = rt.borrow().plan.actionable_count();
            if actionable == 0 {
                w.set_convert_plan_warning("No files to convert with current filters.".into());
                return;
            }
            if output_cfg.mode == OutputMode::InPlaceDelete {
                let (has_raw, has_hbd) = {
                    let r = rt.borrow();
                    (r.plan.has_raw_inputs, r.plan.has_high_bit_depth_inputs)
                };
                let qualifier = match (has_raw, has_hbd) {
                    (true, true) => {
                        " (including camera RAW and >8-bit photos converted to 8-bit sRGB)"
                    }
                    (true, false) => " (including camera RAW files)",
                    (false, true) => " (including >8-bit photos converted to 8-bit sRGB)",
                    (false, false) => "",
                };
                let msg = format!(
                    "Permanently delete {actionable} original {}{qualifier} immediately after each conversion finishes? This frees disk space as you go but cannot be undone.",
                    if actionable == 1 { "file" } else { "files" }
                );
                w.set_convert_delete_confirm_text(msg.into());
                w.set_convert_delete_confirm_open(true);
                return;
            }
            launch_batch(
                &w,
                &state,
                &rt,
                &ctx_op,
                &ctx_sup,
                &ctx_undo,
                &ctx_viewer,
                ctx_player.as_deref(),
            );
        });
    }

    // Confirmed permanent delete -> start batch
    {
        let weak = w.as_weak();
        let state = ctx.state.clone();
        let rt = rt.clone();
        let ctx_op = ctx.operation.clone();
        let ctx_sup = ctx.suppressor.clone();
        let ctx_undo = ctx.undo.clone();
        let ctx_player = ctx.player.clone();
        let ctx_viewer = ctx.viewer.clone();
        w.on_convert_confirm_delete_start(move || {
            let Some(w) = weak.upgrade() else { return };
            w.set_convert_delete_confirm_open(false);
            if ctx_op.get() {
                return;
            }
            rebuild_plan_ui(&w, &state, &rt, false);
            if rt.borrow().plan.actionable_count() == 0 {
                w.set_convert_plan_warning("No files to convert with current filters.".into());
                return;
            }
            launch_batch(
                &w,
                &state,
                &rt,
                &ctx_op,
                &ctx_sup,
                &ctx_undo,
                &ctx_viewer,
                ctx_player.as_deref(),
            );
        });
    }
    {
        let weak = w.as_weak();
        w.on_convert_cancel_delete_confirm(move || {
            if let Some(w) = weak.upgrade() {
                w.set_convert_delete_confirm_open(false);
            }
        });
    }

    // Cancel running batch
    {
        let rt = rt.clone();
        w.on_convert_cancel_run(move || {
            let r = rt.borrow();
            r.cancel.store(true, Ordering::Relaxed);
            r.conflict_gate.cancel();
        });
    }

    // Conflict resolution during batch
    {
        let weak = w.as_weak();
        let rt = rt.clone();
        w.on_convert_resolve_conflict(move |rename, apply_all| {
            if let Some(w) = weak.upgrade() {
                w.set_convert_phase(2);
            }
            rt.borrow().conflict_gate.respond(ConvertConflictReply {
                action: if rename {
                    ConvertConflictAction::Rename
                } else {
                    ConvertConflictAction::Skip
                },
                apply_to_all: apply_all,
            });
        });
    }

    // Open destination folder from Summary
    {
        let rt = rt.clone();
        w.on_convert_open_destination(move || {
            if let Some(dest) = rt.borrow().last_summary_dest.clone() {
                let _ = file_actions::reveal(&dest);
            }
        });
    }

    // Done from Summary -> return to Library
    {
        let weak = w.as_weak();
        let rt = rt.clone();
        w.on_convert_finish_summary(move || {
            let Some(w) = weak.upgrade() else { return };
            {
                let mut r = rt.borrow_mut();
                r.compare.cancel();
                r.compare.cleanup_preview_files();
                r.debounce_timer.stop();
                r.config_save_timer.stop();
                r.clip_scrub_timer.stop();
                r.poll_timer.stop();
                r.video_sample_loaded = false;
                r.start_frame_at = None;
                r.in_flight_start_frame = None;
                r.pending_scrub_ts = None;
                if r.store_dirty {
                    let _ = r.store.save(&presets_path());
                    r.store_dirty = false;
                }
            }
            w.set_convert_phase(0);
            w.set_convert_orig_image(Default::default());
            w.set_convert_conv_image(Default::default());
            w.set_active_page(PAGE_LIBRARY);
            w.invoke_focus_library();
        });
    }
}

fn open_convert_with_paths(
    w: &AppWindow,
    state: &Arc<Mutex<State>>,
    rt: &Rc<RefCell<ConvertRuntime>>,
    viewer: &Rc<viewer::Viewer>,
    player: Option<&viewer::video::Player>,
    paths: Vec<PathBuf>,
) {
    viewer.cancel();
    if let Some(p) = player {
        p.stop();
    }
    w.set_viewer_open(false);

    let (photo_samples, video_samples) = {
        let s = state.lock().unwrap();
        let by_path: HashMap<&Path, &ImageEntry> =
            s.all.iter().map(|e| (e.path.as_path(), e)).collect();
        let mut photos = Vec::new();
        let mut videos = Vec::new();
        for path in &paths {
            if let Some(entry) = by_path.get(path.as_path()) {
                if entry.video {
                    videos.push(entry.path.clone());
                } else {
                    photos.push(entry.path.clone());
                }
            }
        }
        (photos, videos)
    };

    if photo_samples.is_empty() && video_samples.is_empty() {
        return;
    }

    {
        let mut r = rt.borrow_mut();
        r.selected_paths = paths;
        r.photo_samples = photo_samples.clone();
        r.video_samples = video_samples.clone();
        r.photo_sample_idx = 0;
        r.video_sample_idx = 0;
        r.compare.cancel();
        r.compare.cleanup_preview_files();
        r.presets_list = r.store.all_presets();
        sync_presets_ui(w, &r.presets_list, -1);
        sync_recent_destinations(w, &r.store.recent_destinations);
    }

    let (last_photo, last_video, last_output) = {
        let r = rt.borrow();
        (
            r.store.last_photo.clone(),
            r.store.last_video.clone(),
            r.store.last_output.clone(),
        )
    };

    apply_photo_config_to_ui(w, &last_photo);
    apply_video_config_to_ui(w, &last_video, state, rt);
    apply_output_config_to_ui(w, &last_output);

    w.set_convert_include_photos(!photo_samples.is_empty());
    w.set_convert_include_videos(!video_samples.is_empty());
    w.set_convert_photo_count(photo_samples.len() as i32);
    w.set_convert_video_count(video_samples.len() as i32);
    w.set_convert_media_tab(if !photo_samples.is_empty() { 0 } else { 1 });
    let parallel = state.lock().unwrap().settings.convert_parallel.clone();
    crate::app::settings::sync_convert_active_parallel_ui(w, &parallel);
    w.set_convert_phase(1);
    w.set_convert_delete_confirm_open(false);
    w.set_convert_preset_status("".into());
    w.set_convert_plan_warning("".into());

    rebuild_plan_ui(w, state, rt, false);
    start_compare_poller(w, state, rt);
    load_active_sample(w, state, rt, true);

    w.set_active_page(PAGE_CONVERT);
    w.invoke_focus_convert();
}

fn start_compare_poller(
    w: &AppWindow,
    state: &Arc<Mutex<State>>,
    rt: &Rc<RefCell<ConvertRuntime>>,
) {
    let weak = w.as_weak();
    let state_poll = state.clone();
    let rt_poll = rt.clone();
    rt.borrow()
        .poll_timer
        .start(TimerMode::Repeated, Duration::from_millis(33), move || {
            let Some(w) = weak.upgrade() else { return };
            let mut next_scrub_ts: Option<f32> = None;
            {
                let mut r = rt_poll.borrow_mut();
                let current_gen = r.compare.generation.load(Ordering::Relaxed);
                let mut msgs = Vec::new();
                while let Ok(msg) = r.compare.rx.try_recv() {
                    msgs.push(msg);
                }
                for msg in msgs {
                    match msg {
                        CompareMessage::PhotoOriginalReady {
                            gen_id,
                            orig_buf,
                            orig_label,
                            ..
                        } => {
                            if gen_id != current_gen {
                                continue;
                            }
                            r.start_frame_at = None;
                            w.set_convert_orig_width(orig_buf.width() as f32);
                            w.set_convert_orig_height(orig_buf.height() as f32);
                            w.set_convert_orig_image(Image::from_rgba8(orig_buf));
                            w.set_convert_orig_label(orig_label.into());
                        }
                        CompareMessage::PhotoConvertedReady {
                            gen_id,
                            conv_buf,
                            conv_label,
                            status_note,
                        } => {
                            if gen_id != current_gen {
                                continue;
                            }
                            w.set_convert_conv_width(conv_buf.width() as f32);
                            w.set_convert_conv_height(conv_buf.height() as f32);
                            w.set_convert_conv_image(Image::from_rgba8(conv_buf));
                            w.set_convert_conv_label(conv_label.into());
                            w.set_convert_compare_note(status_note.into());
                            w.set_convert_compare_loading(false);
                            w.set_convert_compare_stale(false);
                            w.set_convert_compare_error("".into());
                        }
                        CompareMessage::VideoOriginalReady {
                            gen_id,
                            duration,
                            orig_buf,
                            orig_label,
                            clip_start,
                            ..
                        } => {
                            if gen_id != current_gen {
                                continue;
                            }
                            w.set_convert_video_duration(duration as f32);
                            w.set_convert_clip_start(clip_start as f32);
                            w.set_convert_inspect_offset(0.0);
                            r.video_sample_loaded = true;
                            r.start_frame_at = Some(clip_start as f32);
                            r.in_flight_start_frame = None;
                            r.pending_scrub_ts = None;
                            w.set_convert_orig_width(orig_buf.width() as f32);
                            w.set_convert_orig_height(orig_buf.height() as f32);
                            w.set_convert_orig_image(Image::from_rgba8(orig_buf));
                            w.set_convert_orig_label(orig_label.into());
                            w.set_convert_conv_image(Default::default());
                            w.set_convert_conv_label(
                                "Click \"Test Clip\" to encode a short preview".into(),
                            );
                            w.set_convert_video_projection("".into());
                            w.set_convert_compare_loading(false);
                            w.set_convert_compare_stale(true);
                            w.set_convert_clip_ready(false);
                        }
                        CompareMessage::VideoStartFrameReady { gen_id, orig_buf } => {
                            if gen_id != current_gen {
                                continue;
                            }
                            let completed_ts = r.in_flight_start_frame.take();
                            if let Some(ts) = completed_ts {
                                r.start_frame_at = Some(ts);
                            }
                            w.set_convert_orig_width(orig_buf.width() as f32);
                            w.set_convert_orig_height(orig_buf.height() as f32);
                            w.set_convert_orig_image(Image::from_rgba8(orig_buf));
                            if let Some(pending) = r.pending_scrub_ts.take()
                                && completed_ts.is_none_or(|ts| (ts - pending).abs() > 0.005)
                            {
                                next_scrub_ts = Some(pending);
                            }
                        }
                        CompareMessage::VideoStartFrameFailed { gen_id } => {
                            if gen_id != current_gen {
                                continue;
                            }
                            let failed_ts = r.in_flight_start_frame.take();
                            if let Some(pending) = r.pending_scrub_ts.take()
                                && failed_ts.is_none_or(|ts| (ts - pending).abs() > 0.005)
                            {
                                next_scrub_ts = Some(pending);
                            }
                        }
                        CompareMessage::VideoClipReady {
                            gen_id,
                            clip_path,
                            clip_start,
                            clip_len,
                            orig_buf,
                            conv_buf,
                            conv_label,
                            projection_label,
                            status_note,
                        } => {
                            if gen_id != current_gen {
                                let _ = std::fs::remove_file(&clip_path);
                                continue;
                            }
                            let source_path = r
                                .video_samples
                                .get(r.video_sample_idx)
                                .cloned()
                                .unwrap_or_default();
                            r.compare.last_video_clip = Some(VideoClipState {
                                source_path,
                                clip_path,
                                clip_start,
                                clip_len,
                            });
                            r.video_sample_loaded = true;
                            r.start_frame_at = (w.get_convert_inspect_offset() <= 0.005)
                                .then_some(clip_start as f32);
                            r.in_flight_start_frame = None;
                            r.pending_scrub_ts = None;
                            w.set_convert_orig_width(orig_buf.width() as f32);
                            w.set_convert_orig_height(orig_buf.height() as f32);
                            w.set_convert_orig_image(Image::from_rgba8(orig_buf));
                            w.set_convert_conv_width(conv_buf.width() as f32);
                            w.set_convert_conv_height(conv_buf.height() as f32);
                            w.set_convert_conv_image(Image::from_rgba8(conv_buf));
                            w.set_convert_conv_label(conv_label.into());
                            w.set_convert_video_projection(projection_label.into());
                            w.set_convert_compare_note(status_note.into());
                            w.set_convert_compare_loading(false);
                            w.set_convert_compare_stale(false);
                            w.set_convert_clip_ready(true);
                            w.set_convert_compare_error("".into());
                        }
                        CompareMessage::VideoFramePairReady {
                            gen_id,
                            orig_buf,
                            conv_buf,
                        } => {
                            if gen_id != current_gen {
                                continue;
                            }
                            r.start_frame_at = None;
                            w.set_convert_orig_width(orig_buf.width() as f32);
                            w.set_convert_orig_height(orig_buf.height() as f32);
                            w.set_convert_orig_image(Image::from_rgba8(orig_buf));
                            w.set_convert_conv_width(conv_buf.width() as f32);
                            w.set_convert_conv_height(conv_buf.height() as f32);
                            w.set_convert_conv_image(Image::from_rgba8(conv_buf));
                            w.set_convert_compare_loading(false);
                        }
                        CompareMessage::Error { gen_id, message } => {
                            if gen_id != current_gen {
                                continue;
                            }
                            w.set_convert_compare_loading(false);
                            w.set_convert_compare_error(message.into());
                        }
                    }
                }
            }
            if let Some(ts) = next_scrub_ts {
                preview_active_video_start_frame_at(&w, &state_poll, &rt_poll, ts);
            }
        });
}

fn clamped_clip_start(w: &AppWindow) -> f32 {
    let raw = w.get_convert_clip_start().max(0.0);
    let dur = w.get_convert_video_duration();
    if dur > 0.0 {
        raw.min((dur - 0.05).max(0.0))
    } else {
        raw
    }
}

fn preview_active_video_start_frame_at(
    w: &AppWindow,
    state: &Arc<Mutex<State>>,
    rt: &Rc<RefCell<ConvertRuntime>>,
    start: f32,
) {
    if w.get_convert_media_tab() != 1 {
        return;
    }
    let path = {
        let r = rt.borrow();
        r.video_samples.get(r.video_sample_idx).cloned()
    };
    let Some(path) = path else { return };
    let entry = {
        let s = state.lock().unwrap();
        s.all.iter().find(|e| e.path == path).cloned()
    };
    let Some(entry) = entry else { return };
    let mut r = rt.borrow_mut();
    r.in_flight_start_frame = Some(start);
    r.compare.preview_video_start_frame(entry, f64::from(start));
}

fn load_active_sample(
    w: &AppWindow,
    state: &Arc<Mutex<State>>,
    rt: &Rc<RefCell<ConvertRuntime>>,
    reset_zoom: bool,
) {
    {
        let mut r = rt.borrow_mut();
        r.clip_scrub_timer.stop();
        r.video_sample_loaded = false;
        r.start_frame_at = None;
        r.in_flight_start_frame = None;
        r.pending_scrub_ts = None;
    }
    let is_video_tab = w.get_convert_media_tab() == 1;
    let (sample_path, idx, total) = {
        let r = rt.borrow();
        if is_video_tab {
            let p = r.video_samples.get(r.video_sample_idx).cloned();
            (p, r.video_sample_idx, r.video_samples.len())
        } else {
            let p = r.photo_samples.get(r.photo_sample_idx).cloned();
            (p, r.photo_sample_idx, r.photo_samples.len())
        }
    };
    let Some(path) = sample_path else {
        w.set_convert_sample_title("No sample".into());
        w.set_convert_sample_position("".into());
        return;
    };

    w.set_convert_sample_is_video(is_video_tab);
    w.set_convert_sample_title(sample_file_name(&path).into());
    w.set_convert_sample_position(format!("{} / {}", idx + 1, total).into());
    w.set_convert_can_prev_sample(idx > 0);
    w.set_convert_can_next_sample(idx + 1 < total);
    w.set_convert_compare_error("".into());
    if reset_zoom {
        w.set_convert_compare_revision(w.get_convert_compare_revision().wrapping_add(1));
    }

    if is_video_tab {
        let entry = {
            let s = state.lock().unwrap();
            s.all.iter().find(|e| e.path == path).cloned()
        };
        if let Some(entry) = entry {
            w.set_convert_compare_loading(true);
            w.set_convert_compare_note("Loading video frame…".into());
            rt.borrow_mut().compare.load_video_sample(entry);
        }
    } else {
        trigger_compare_now(w, state, rt);
    }
}

fn trigger_compare_now(w: &AppWindow, state: &Arc<Mutex<State>>, rt: &Rc<RefCell<ConvertRuntime>>) {
    {
        let mut r = rt.borrow_mut();
        r.clip_scrub_timer.stop();
        r.in_flight_start_frame = None;
        r.pending_scrub_ts = None;
    }
    let is_video_tab = w.get_convert_media_tab() == 1;
    let path = {
        let r = rt.borrow();
        if is_video_tab {
            r.video_samples.get(r.video_sample_idx).cloned()
        } else {
            r.photo_samples.get(r.photo_sample_idx).cloned()
        }
    };
    let Some(path) = path else { return };
    let (entry, local_rot) = {
        let s = state.lock().unwrap();
        let entry = s.all.iter().find(|e| e.path == path).cloned();
        let rot = s.edits.get(&path).map_or(0, |e| e.rotation);
        (entry, rot)
    };
    let Some(entry) = entry else { return };

    w.set_convert_compare_error("".into());
    w.set_convert_compare_loading(true);
    let preserve = w.get_convert_preserve_metadata();

    if is_video_tab {
        let vcfg = read_video_config(w, rt);
        let start = f64::from(w.get_convert_clip_start()).max(0.0);
        let len = clip_length_from_index(w.get_convert_clip_length_index());
        let offset = f64::from(w.get_convert_inspect_offset()).clamp(0.0, len);
        w.set_convert_compare_note(format!("Encoding {:.0}s test clip…", len).into());
        rt.borrow_mut()
            .compare
            .run_video_test_clip(entry, vcfg, preserve, start, len, offset);
    } else {
        let pcfg = read_photo_config(w);
        w.set_convert_compare_note(format!("Encoding {} preview…", pcfg.format.label()).into());
        rt.borrow_mut()
            .compare
            .run_photo_compare(entry, local_rot, pcfg, preserve);
    }
}

fn on_config_changed(w: &AppWindow, state: &Arc<Mutex<State>>, rt: &Rc<RefCell<ConvertRuntime>>) {
    // Clear the lossless flag when switching to a photo format that doesn't expose it (JPEG/AVIF/PNG).
    let pfmt = PhotoFormat::from_index(w.get_convert_photo_format());
    if !matches!(pfmt, PhotoFormat::Webp | PhotoFormat::Jxl) && w.get_convert_photo_lossless() {
        w.set_convert_photo_lossless(false);
    }

    // Auto-enable skip-if-larger when switching into an in-place mode.
    let new_mode = OutputMode::from_index(w.get_convert_output_mode());
    {
        let mut r = rt.borrow_mut();
        if new_mode.is_in_place() && !r.last_output_mode.is_in_place() {
            w.set_convert_skip_if_larger(true);
        }
        r.last_output_mode = new_mode;
    }

    // Keep video container & encoder list synced when codec or HW toggle changes.
    let vcodec = VideoCodec::from_index(w.get_convert_video_codec());
    let use_hw = w.get_convert_video_use_hw();
    let cur_container = VideoContainer::from_index(w.get_convert_video_container());
    if !vcodec.compatible_with_container(cur_container) {
        w.set_convert_video_container(vcodec.default_container().index());
    }
    let reset_encoder = {
        let mut r = rt.borrow_mut();
        let changed = vcodec != r.last_video_codec || use_hw != r.last_video_use_hw;
        r.last_video_codec = vcodec;
        r.last_video_use_hw = use_hw;
        if changed {
            r.pending_encoder_name = None;
        }
        changed
    };
    if reset_encoder {
        w.set_convert_video_encoder_index(0);
    }
    sync_video_encoders_for_codec(w, vcodec, state, rt);

    // Update mapped CRF label for video slider.
    let vcfg = read_video_config(w, rt);
    w.set_convert_video_quality_label(
        format!("{} (CRF {})", vcfg.quality, vcfg.mapped_crf()).into(),
    );

    // Sync active-format parallel toggle & inline warning.
    let parallel = state.lock().unwrap().settings.convert_parallel.clone();
    crate::app::settings::sync_convert_active_parallel_ui(w, &parallel);

    // Update in-memory last-used settings and debounce disk persistence + plan filesystem stats
    // so continuous slider drags never block the UI thread with synchronous disk I/O.
    let pcfg = read_photo_config(w);
    let ocfg = read_output_config(w);
    {
        let mut r = rt.borrow_mut();
        r.store.last_photo = pcfg.clone();
        r.store.last_video = vcfg;
        r.store.last_output = ocfg;
        r.store_dirty = true;
    }
    {
        let weak = w.as_weak();
        let state = state.clone();
        let rt_save = rt.clone();
        rt.borrow().config_save_timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(180),
            move || {
                let Some(w) = weak.upgrade() else { return };
                {
                    let mut r = rt_save.borrow_mut();
                    if r.store_dirty {
                        let _ = r.store.save(&presets_path());
                        r.store_dirty = false;
                    }
                }
                rebuild_plan_ui(&w, &state, &rt_save, true);
            },
        );
    }

    // Smart auto-debounce for fast photo codecs, manual button for slow photo codecs & video.
    let is_video_tab = w.get_convert_media_tab() == 1;
    if !is_video_tab && pcfg.format.is_fast_preview() {
        let weak = w.as_weak();
        let state = state.clone();
        let rt_deb = rt.clone();
        rt.borrow().debounce_timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(280),
            move || {
                if let Some(w) = weak.upgrade() {
                    trigger_compare_now(&w, &state, &rt_deb);
                }
            },
        );
    } else {
        {
            let mut r = rt.borrow_mut();
            r.debounce_timer.stop();
            r.clip_scrub_timer.stop();
            r.in_flight_start_frame = None;
            r.pending_scrub_ts = None;
            // Cancel any in-flight slow photo or video test encode so an obsolete result
            // cannot arrive later and clear the stale badge.
            r.compare.cancel();
        }
        w.set_convert_compare_loading(false);
        w.set_convert_compare_stale(true);
    }
}

fn rebuild_plan_ui(
    w: &AppWindow,
    state: &Arc<Mutex<State>>,
    rt: &Rc<RefCell<ConvertRuntime>>,
    reload_sample_if_changed: bool,
) {
    let pcfg = read_photo_config(w);
    let vcfg = read_video_config(w, rt);
    let ocfg = read_output_config(w);
    let include_photos = w.get_convert_include_photos();
    let include_videos = w.get_convert_include_videos();
    let source_root = PathBuf::from(w.get_folder().as_str());

    let selected_paths = rt.borrow().selected_paths.clone();
    let plan = {
        let s = state.lock().unwrap();
        build_plan(
            &selected_paths,
            &s.all,
            &s.edits,
            &s.pairs,
            w.get_pair_files(),
            &source_root,
            &pcfg,
            &vcfg,
            &ocfg,
            include_photos,
            include_videos,
        )
    };

    let actionable = plan.actionable_count();
    w.set_convert_has_pairs(plan.has_pairs);
    w.set_convert_actionable_count(actionable as i32);

    let mut summary = format!(
        "{actionable} {} · {}",
        if actionable == 1 { "file" } else { "files" },
        format_bytes(plan.total_input_bytes)
    );
    if plan.skipped_preflight > 0 {
        summary.push_str(&format!(" · {} skipped", plan.skipped_preflight));
    }
    w.set_convert_plan_summary(summary.into());

    let warning = if plan.has_raw_inputs && ocfg.mode.is_in_place() {
        "Note: RAW files will be developed to 8-bit sRGB and RAW+JPEG pairing will break."
    } else if plan.has_raw_inputs {
        "Note: RAW files will be developed to 8-bit sRGB using LibRaw."
    } else if plan.has_high_bit_depth_inputs {
        "Note: High bit-depth (>8-bit) photos will be converted to 8-bit sRGB (choose PNG to preserve 16-bit)."
    } else {
        ""
    };
    w.set_convert_plan_warning(warning.into());

    // Keep photo samples, switcher controls, and header photo count aligned with the active
    // RAW+JPEG pair mode so the compare viewport inspects the exact files that will be converted.
    let plan_photo_samples: Vec<PathBuf> = plan
        .items
        .iter()
        .filter(|it| !it.entry.video)
        .map(|it| it.entry.path.clone())
        .collect();
    let mut reload_sample = false;
    let mut sample_bar_update: Option<(usize, usize)> = None;
    {
        let mut r = rt.borrow_mut();
        if !plan_photo_samples.is_empty() && plan_photo_samples != r.photo_samples {
            let prev_active = r.photo_samples.get(r.photo_sample_idx).cloned();
            let next_idx = prev_active
                .as_ref()
                .and_then(|p| plan_photo_samples.iter().position(|x| x == p))
                .unwrap_or(0);
            let active_changed =
                prev_active.as_deref() != plan_photo_samples.get(next_idx).map(PathBuf::as_path);
            let total_photos = plan_photo_samples.len();
            r.photo_samples = plan_photo_samples;
            r.photo_sample_idx = next_idx;
            w.set_convert_photo_count(total_photos as i32);
            if w.get_convert_media_tab() == 0 {
                sample_bar_update = Some((next_idx, total_photos));
                reload_sample = active_changed;
            }
        }
        r.plan = plan;
    }
    if let Some((idx, total)) = sample_bar_update {
        w.set_convert_sample_position(format!("{} / {}", idx + 1, total).into());
        w.set_convert_can_prev_sample(idx > 0);
        w.set_convert_can_next_sample(idx + 1 < total);
    }
    if reload_sample_if_changed && reload_sample {
        load_active_sample(w, state, rt, false);
    }
}

#[allow(clippy::too_many_arguments)]
fn launch_batch(
    w: &AppWindow,
    state: &Arc<Mutex<State>>,
    rt: &Rc<RefCell<ConvertRuntime>>,
    operation: &Rc<std::cell::Cell<bool>>,
    suppressor: &Arc<Mutex<crate::app::library::watcher::WatcherSuppressor>>,
    undo: &Rc<RefCell<Vec<UndoAction>>>,
    viewer: &Rc<viewer::Viewer>,
    player: Option<&viewer::video::Player>,
) {
    viewer.cancel();
    if let Some(p) = player {
        p.stop();
    }
    operation.set(true);

    let pcfg = read_photo_config(w);
    let vcfg = read_video_config(w, rt);
    let ocfg = read_output_config(w);
    let open_folder = PathBuf::from(w.get_folder().as_str());

    let (plan, cancel, gate) = {
        let mut r = rt.borrow_mut();
        r.compare.cancel();
        r.debounce_timer.stop();
        r.config_save_timer.stop();
        r.clip_scrub_timer.stop();
        r.in_flight_start_frame = None;
        r.pending_scrub_ts = None;
        if r.store_dirty {
            let _ = r.store.save(&presets_path());
            r.store_dirty = false;
        }
        r.cancel = Arc::new(AtomicBool::new(false));
        r.conflict_gate = ConvertConflictGate::new();
        (r.plan.clone(), r.cancel.clone(), r.conflict_gate.clone())
    };
    let concurrency = {
        let s = state.lock().unwrap();
        ConvertConcurrency {
            photo_workers: s
                .settings
                .convert_parallel
                .effective_photo_workers(pcfg.format),
            video_workers: s.settings.convert_parallel.effective_video_workers(),
        }
    };

    w.set_convert_phase(2);
    w.set_convert_run_completed(0);
    w.set_convert_run_total(plan.items.len() as i32);
    w.set_convert_run_progress(0.0);
    w.set_convert_run_current("Starting…".into());
    w.set_convert_run_detail("".into());
    w.set_convert_run_saved("".into());

    let (tx, rx) = mpsc::channel();
    rt.borrow_mut().run_rx = Some(rx);
    let sup_worker = suppressor.clone();

    std::thread::spawn(move || {
        run_batch(
            &plan,
            &pcfg,
            &vcfg,
            &ocfg,
            concurrency,
            &open_folder,
            &gate,
            cancel,
            move |ev| {
                let _ = tx.send(ev);
            },
            move |paths| SuppressGuard::new(sup_worker.clone(), paths, WATCH_SUPPRESS_TTL),
        );
    });

    poll_batch(
        w.as_weak(),
        state.clone(),
        rt.clone(),
        operation.clone(),
        undo.clone(),
    );
}

fn poll_batch(
    weak: slint::Weak<AppWindow>,
    state: Arc<Mutex<State>>,
    rt: Rc<RefCell<ConvertRuntime>>,
    operation: Rc<std::cell::Cell<bool>>,
    undo: Rc<RefCell<Vec<UndoAction>>>,
) {
    Timer::single_shot(Duration::from_millis(40), move || {
        let Some(w) = weak.upgrade() else { return };
        let mut finished: Option<ConvertSummary> = None;
        let mut disconnected = false;
        {
            let mut r = rt.borrow_mut();
            if let Some(ref rx) = r.run_rx {
                loop {
                    match rx.try_recv() {
                        Ok(ConvertEvent::Progress {
                            completed,
                            total,
                            current_name,
                            file_fraction,
                            detail,
                            bytes_saved,
                        }) => {
                            w.set_convert_run_completed(completed as i32);
                            w.set_convert_run_total(total as i32);
                            let overall = if total > 0 {
                                ((completed as f32) + file_fraction.max(0.0)) / (total as f32)
                            } else {
                                0.0
                            };
                            w.set_convert_run_progress(overall.clamp(0.0, 1.0));
                            w.set_convert_run_current(current_name.into());
                            w.set_convert_run_detail(detail.into());
                            let saved_label = if bytes_saved > 0 {
                                format!("{} saved so far", format_bytes(bytes_saved as u64))
                            } else {
                                String::new()
                            };
                            w.set_convert_run_saved(saved_label.into());
                        }
                        Ok(ConvertEvent::Conflict(prompt)) => {
                            w.set_convert_conflict_file_name(prompt.file_name.into());
                            w.set_convert_conflict_target_path(prompt.target_path.into());
                            w.set_convert_conflict_renamed_name(prompt.renamed_name.into());
                            w.set_convert_conflict_sizes(
                                format!(
                                    "Existing: {}  ·  Source: {}",
                                    format_bytes(prompt.existing_size),
                                    format_bytes(prompt.incoming_size)
                                )
                                .into(),
                            );
                            w.set_convert_conflict_remaining(prompt.remaining_count as i32);
                            w.set_convert_conflict_remember(false);
                            w.set_convert_phase(3);
                        }
                        Ok(ConvertEvent::Done(summary)) => {
                            finished = Some(summary);
                            break;
                        }
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            disconnected = true;
                            break;
                        }
                    }
                }
            }
            if finished.is_some() || disconnected {
                r.run_rx = None;
            }
        }

        if let Some(summary) = finished {
            apply_batch_summary(&w, &state, &rt, &operation, &undo, summary);
        } else if disconnected {
            operation.set(false);
            w.set_convert_phase(1);
        } else {
            poll_batch(weak, state, rt, operation, undo);
        }
    });
}

fn apply_batch_summary(
    w: &AppWindow,
    state: &Arc<Mutex<State>>,
    rt: &Rc<RefCell<ConvertRuntime>>,
    operation: &Rc<std::cell::Cell<bool>>,
    undo: &Rc<RefCell<Vec<UndoAction>>>,
    summary: ConvertSummary,
) {
    let current_folder = PathBuf::from(w.get_folder().as_str());
    let (exif_decoder, recursive) = {
        let s = state.lock().unwrap();
        (s.exif_decoder, s.recursive)
    };

    // Reconcile library state:
    // 1. Synchronously evict replaced/modified paths and stale thumbnails immediately so
    //    clicking Done never exposes already-deleted originals.
    // 2. Re-inspect converted outputs on a background thread while keeping `operation` busy
    //    and deferring `UndoAction::Convert` until inspection completes so Undo can never race
    //    with the post-batch catalog update.
    let mut to_remove: Vec<PathBuf> = Vec::new();
    let mut to_inspect: Vec<PathBuf> = Vec::new();

    for (orig, target) in &summary.replaced_paths {
        to_remove.push(orig.clone());
        if orig != target {
            to_remove.push(target.clone());
        }
        let in_library = !current_folder.as_os_str().is_empty()
            && if recursive {
                target.starts_with(&current_folder)
            } else {
                target.parent() == Some(current_folder.as_path())
            };
        if in_library && target.is_file() {
            to_inspect.push(target.clone());
        }
    }
    for created in &summary.created_paths {
        let in_library = !current_folder.as_os_str().is_empty()
            && if recursive {
                created.starts_with(&current_folder)
            } else {
                created.parent() == Some(current_folder.as_path())
            };
        if in_library && created.is_file() {
            to_remove.push(created.clone());
            to_inspect.push(created.clone());
        }
    }

    if !to_remove.is_empty() {
        let mut s = state.lock().unwrap();
        for p in to_remove.iter().chain(to_inspect.iter()) {
            if let Some(cached_png) = s.thumbs.remove(p) {
                let _ = std::fs::remove_file(cached_png);
            }
            crate::app::library::projection::thumb_cache_remove(p);
            s.failed_thumbs.remove(p);
        }
        remove_paths_from_state(&mut s, &to_remove);
        s.pairs = crate::app::library::catalog::pairs(&s.all);
        refresh_filter_options(w, &mut s);
        project_with_selection(w, &mut s, None, None);
    }

    let pending_undo = summary.undo.clone();
    if !to_inspect.is_empty() {
        let (tx, rx) = mpsc::channel();
        let inspect_paths = to_inspect.clone();
        std::thread::spawn(move || {
            let inspected: Vec<ImageEntry> = inspect_paths
                .iter()
                .filter(|p| p.is_file())
                .map(|p| {
                    let is_vid = matches!(
                        p.extension()
                            .and_then(|e| e.to_str())
                            .map(|s| s.to_ascii_lowercase())
                            .as_deref(),
                        Some("mp4" | "mkv" | "webm" | "mov")
                    );
                    crate::media::inspect_file(p, exif_decoder, is_vid)
                })
                .collect();
            let _ = tx.send(inspected);
        });
        let state_bg = state.clone();
        let expected_folder = current_folder.clone();
        let op_bg = operation.clone();
        let undo_bg = undo.clone();
        crate::app::poll_channel_25ms(w.as_weak(), rx, move |w, inspected| {
            if Path::new(w.get_folder().as_str()) == expected_folder.as_path() {
                let mut s = state_bg.lock().unwrap();
                let mut dedup: Vec<PathBuf> = Vec::with_capacity(inspected.len());
                for entry in &inspected {
                    if let Some(cached_png) = s.thumbs.remove(&entry.path) {
                        let _ = std::fs::remove_file(cached_png);
                    }
                    crate::app::library::projection::thumb_cache_remove(&entry.path);
                    s.failed_thumbs.remove(&entry.path);
                    dedup.push(entry.path.clone());
                }
                remove_paths_from_state(&mut s, &dedup);
                let write_meta = s.settings.write_metadata;
                for entry in inspected {
                    if !entry.path.is_file() {
                        continue;
                    }
                    let edit = crate::app::library::records::Edit::load(
                        &entry,
                        write_meta,
                        crate::app::library::records::added_at(&entry.path),
                    );
                    s.edits.insert(entry.path.clone(), edit);
                    s.all.push(entry);
                }
                crate::app::state::rebuild_entry_index(&mut s);
                s.pairs = crate::app::library::catalog::pairs(&s.all);
                refresh_filter_options(&w, &mut s);
                project_with_selection(&w, &mut s, None, None);
            }
            if let Some(undo_rec) = pending_undo {
                undo_bg.borrow_mut().push(UndoAction::Convert(undo_rec));
            }
            op_bg.set(false);
        });
    } else {
        if let Some(undo_rec) = pending_undo {
            undo.borrow_mut().push(UndoAction::Convert(undo_rec));
        }
        operation.set(false);
    }

    let title = if summary.cancelled {
        "Conversion cancelled"
    } else if summary.failed > 0 && summary.converted == 0 {
        "Conversion failed"
    } else {
        "Conversion complete"
    };
    let mut parts = vec![format!("{} converted", summary.converted)];
    if summary.skipped > 0 {
        parts.push(format!("{} skipped", summary.skipped));
    }
    if summary.failed > 0 {
        parts.push(format!("{} failed", summary.failed));
    }
    let detail = if summary.converted > 0 {
        format!(
            "{} · {} → {} ({})",
            parts.join(" · "),
            format_bytes(summary.total_input_bytes),
            format_bytes(summary.total_output_bytes),
            format_savings(summary.total_input_bytes, summary.total_output_bytes)
        )
    } else {
        parts.join(" · ")
    };

    rt.borrow_mut().last_summary_dest = if summary.output_mode == OutputMode::SaveToFolder
        && !summary.destination.as_os_str().is_empty()
    {
        Some(summary.destination.clone())
    } else {
        None
    };

    w.set_convert_summary_title(title.into());
    w.set_convert_summary_detail(detail.into());
    w.set_convert_summary_error(summary.first_error.unwrap_or_default().into());
    w.set_convert_summary_can_open_dest(rt.borrow().last_summary_dest.is_some());
    w.set_convert_summary_notes(ModelRc::new(VecModel::from(
        summary
            .skip_notes
            .into_iter()
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    )));
    w.set_convert_phase(4);

    if summary.output_mode == OutputMode::InPlaceTrash && summary.converted > 0 {
        notice(
            w,
            Ok(format!(
                "Converted {} {} (originals moved to Trash · Undo available)",
                summary.converted,
                if summary.converted == 1 {
                    "file"
                } else {
                    "files"
                }
            )),
        );
    }
}

fn sync_presets_ui(w: &AppWindow, presets: &[SavedPreset], active_idx: i32) {
    let labels: Vec<SharedString> = presets
        .iter()
        .map(|p| {
            let tag = match p.kind {
                PresetKind::Photo => "Photo",
                PresetKind::Video => "Video",
                PresetKind::Both => "All",
            };
            SharedString::from(if p.builtin {
                format!("{} ({tag})", p.name)
            } else {
                format!("★ {} ({tag})", p.name)
            })
        })
        .collect();
    let items: Vec<ConvertPresetItem> = presets
        .iter()
        .map(|p| ConvertPresetItem {
            id: p.id.as_str().into(),
            name: p.name.as_str().into(),
            kind: match p.kind {
                PresetKind::Photo => "photo",
                PresetKind::Video => "video",
                PresetKind::Both => "both",
            }
            .into(),
            builtin: p.builtin,
        })
        .collect();
    w.set_convert_preset_labels(ModelRc::new(VecModel::from(labels)));
    w.set_convert_presets(ModelRc::new(VecModel::from(items)));
    w.set_convert_preset_index(active_idx);
    let deletable = usize::try_from(active_idx)
        .ok()
        .and_then(|i| presets.get(i))
        .is_some_and(|p| !p.builtin);
    w.set_convert_preset_deletable(deletable);
}

fn sync_recent_destinations(w: &AppWindow, recent: &[PathBuf]) {
    // Show the 3 most recent destinations as quick chips so they stay clean inside the sidebar.
    let items: Vec<ConvertRecentFolder> = recent
        .iter()
        .take(3)
        .map(|p| {
            let label = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| p.to_string_lossy().into_owned());
            ConvertRecentFolder {
                path: p.to_string_lossy().as_ref().into(),
                label: label.into(),
            }
        })
        .collect();
    w.set_convert_recent_destinations(ModelRc::new(VecModel::from(items)));
}

fn sync_video_encoders_for_codec(
    w: &AppWindow,
    codec: VideoCodec,
    state: &Arc<Mutex<State>>,
    rt: &Rc<RefCell<ConvertRuntime>>,
) {
    let Some(caps) = video::capabilities_cached() else {
        w.set_convert_video_hw_available(false);
        w.set_convert_video_hw_label("Probing hardware encoders…".into());
        w.set_convert_video_encoder_options(ModelRc::new(VecModel::from(vec![
            SharedString::from("Auto"),
        ])));
        w.set_convert_video_encoder_index(0);
        let should_probe = {
            let mut r = rt.borrow_mut();
            r.encoder_names = vec![String::new()];
            if r.video_caps_probing {
                false
            } else {
                r.video_caps_probing = true;
                true
            }
        };
        if should_probe {
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = video::capabilities();
                let _ = tx.send(());
            });
            let state_bg = state.clone();
            let rt_bg = rt.clone();
            crate::app::poll_channel_25ms(w.as_weak(), rx, move |w, ()| {
                rt_bg.borrow_mut().video_caps_probing = false;
                let active_codec = VideoCodec::from_index(w.get_convert_video_codec());
                sync_video_encoders_for_codec(&w, active_codec, &state_bg, &rt_bg);
                let parallel = state_bg.lock().unwrap().settings.convert_parallel.clone();
                crate::app::settings::sync_convert_active_parallel_ui(&w, &parallel);
            });
        }
        return;
    };

    let list = caps.encoders_for(codec);
    let hw = caps.hardware_encoder(codec);
    w.set_convert_video_hw_available(hw.is_some());
    let short_hw_label = hw.map_or("Unavailable", |e| match e.name.as_str() {
        n if n.ends_with("_videotoolbox") => "VideoToolbox",
        n if n.ends_with("_nvenc") => "NVIDIA NVENC",
        n if n.ends_with("_qsv") => "Intel QSV",
        n if n.ends_with("_amf") => "AMD AMF",
        n if n.ends_with("_vaapi") => "VA-API",
        _ => e.label.as_str(),
    });
    w.set_convert_video_hw_label(short_hw_label.into());

    let mut labels = vec![SharedString::from("Auto")];
    let mut names = vec![String::new()];
    for enc in list {
        labels.push(SharedString::from(enc.label.as_str()));
        names.push(enc.name.clone());
    }
    let desired_idx = {
        let mut r = rt.borrow_mut();
        let pending = r.pending_encoder_name.take();
        r.encoder_names = names.clone();
        if let Some(pending_name) = pending {
            names
                .iter()
                .position(|n| n == &pending_name)
                .map_or(0, |i| i as i32)
        } else {
            let current_idx = w.get_convert_video_encoder_index();
            if usize::try_from(current_idx).is_ok_and(|i| i < names.len()) {
                current_idx
            } else {
                0
            }
        }
    };
    w.set_convert_video_encoder_options(ModelRc::new(VecModel::from(labels)));
    w.set_convert_video_encoder_index(desired_idx);
}

fn apply_photo_config_to_ui(w: &AppWindow, cfg: &PhotoConfig) {
    w.set_convert_photo_format(cfg.format.index());
    w.set_convert_photo_quality(i32::from(cfg.quality));
    w.set_convert_photo_speed(cfg.speed.index());
    w.set_convert_photo_lossless(cfg.lossless);
    w.set_convert_jpeg_subsampling(cfg.jpeg_subsampling.index());
    w.set_convert_jpeg_progressive(cfg.jpeg_progressive);
    w.set_convert_webp_sharp_yuv(cfg.webp_sharp_yuv);
    w.set_convert_jxl_lossless_jpeg(cfg.jxl_lossless_jpeg);
    w.set_convert_resize_mode(cfg.resize_mode.index());
    w.set_convert_resize_max_edge(cfg.resize_max_edge as i32);
    w.set_convert_resize_percent(i32::from(cfg.resize_percent));
    w.set_convert_bake_rotation(cfg.bake_rotation);
}

fn apply_video_config_to_ui(
    w: &AppWindow,
    cfg: &VideoConfig,
    state: &Arc<Mutex<State>>,
    rt: &Rc<RefCell<ConvertRuntime>>,
) {
    w.set_convert_video_codec(cfg.codec.index());
    w.set_convert_video_container(cfg.container.index());
    w.set_convert_video_quality(i32::from(cfg.quality));
    w.set_convert_video_speed(cfg.speed.index());
    w.set_convert_video_use_hw(cfg.use_hardware);
    w.set_convert_video_ten_bit(cfg.ten_bit);
    w.set_convert_video_res_cap(cfg.resolution_cap.index());
    w.set_convert_video_fps_cap(cfg.fps_cap.index());
    w.set_convert_video_audio_mode(cfg.audio_mode.index());
    w.set_convert_video_audio_bitrate(i32::from(cfg.audio_bitrate_kbps));
    {
        let mut r = rt.borrow_mut();
        r.last_video_codec = cfg.codec;
        r.last_video_use_hw = cfg.use_hardware;
        r.pending_encoder_name = (!cfg.encoder.is_empty()).then(|| cfg.encoder.clone());
    }
    w.set_convert_video_encoder_index(0);
    sync_video_encoders_for_codec(w, cfg.codec, state, rt);
    w.set_convert_video_quality_label(format!("{} (CRF {})", cfg.quality, cfg.mapped_crf()).into());
}

fn apply_output_config_to_ui(w: &AppWindow, cfg: &OutputConfig) {
    w.set_convert_output_mode(cfg.mode.index());
    w.set_convert_destination(cfg.destination.to_string_lossy().as_ref().into());
    w.set_convert_preserve_subfolders(cfg.preserve_subfolders);
    w.set_convert_collision_policy(cfg.collision.index());
    w.set_convert_preserve_metadata(cfg.preserve_metadata);
    w.set_convert_skip_if_larger(cfg.skip_if_larger);
    w.set_convert_skip_same_format(cfg.skip_same_format);
    w.set_convert_pair_mode(cfg.pair_mode.index());
}

fn read_photo_config(w: &AppWindow) -> PhotoConfig {
    PhotoConfig {
        format: PhotoFormat::from_index(w.get_convert_photo_format()),
        quality: w.get_convert_photo_quality().clamp(1, 100) as u8,
        speed: SpeedPreset::from_index(w.get_convert_photo_speed()),
        lossless: w.get_convert_photo_lossless(),
        jpeg_subsampling: JpegSubsampling::from_index(w.get_convert_jpeg_subsampling()),
        jpeg_progressive: w.get_convert_jpeg_progressive(),
        webp_sharp_yuv: w.get_convert_webp_sharp_yuv(),
        webp_method: None,
        avif_speed: None,
        jxl_effort: None,
        jxl_lossless_jpeg: w.get_convert_jxl_lossless_jpeg(),
        png_level: None,
        resize_mode: ResizeMode::from_index(w.get_convert_resize_mode()),
        resize_max_edge: w.get_convert_resize_max_edge().clamp(256, 16384) as u32,
        resize_percent: w.get_convert_resize_percent().clamp(10, 100) as u8,
        bake_rotation: w.get_convert_bake_rotation(),
    }
}

fn read_video_config(w: &AppWindow, rt: &Rc<RefCell<ConvertRuntime>>) -> VideoConfig {
    let enc_idx = w.get_convert_video_encoder_index();
    let encoder = {
        let r = rt.borrow();
        let selected = usize::try_from(enc_idx)
            .ok()
            .and_then(|i| r.encoder_names.get(i).cloned())
            .unwrap_or_default();
        if selected.is_empty() && enc_idx == 0 {
            r.pending_encoder_name.clone().unwrap_or_default()
        } else {
            selected
        }
    };
    VideoConfig {
        codec: VideoCodec::from_index(w.get_convert_video_codec()),
        container: VideoContainer::from_index(w.get_convert_video_container()),
        quality: w.get_convert_video_quality().clamp(1, 100) as u8,
        speed: SpeedPreset::from_index(w.get_convert_video_speed()),
        encoder,
        use_hardware: w.get_convert_video_use_hw(),
        target_bitrate_kbps: None,
        ten_bit: w.get_convert_video_ten_bit(),
        resolution_cap: VideoResolutionCap::from_index(w.get_convert_video_res_cap()),
        fps_cap: VideoFpsCap::from_index(w.get_convert_video_fps_cap()),
        audio_mode: AudioMode::from_index(w.get_convert_video_audio_mode()),
        audio_bitrate_kbps: w.get_convert_video_audio_bitrate().clamp(64, 512) as u16,
    }
}

fn read_output_config(w: &AppWindow) -> OutputConfig {
    OutputConfig {
        mode: OutputMode::from_index(w.get_convert_output_mode()),
        destination: PathBuf::from(w.get_convert_destination().as_str()),
        preserve_subfolders: w.get_convert_preserve_subfolders(),
        collision: CollisionPolicy::from_index(w.get_convert_collision_policy()),
        preserve_metadata: w.get_convert_preserve_metadata(),
        skip_if_larger: w.get_convert_skip_if_larger(),
        skip_same_format: w.get_convert_skip_same_format(),
        pair_mode: PairConvertMode::from_index(w.get_convert_pair_mode()),
    }
}
