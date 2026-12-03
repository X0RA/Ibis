use crate::media::{ExifDecoder, ScanFilter, encode::PhotoFormat};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConvertParallelSettings {
    /// 0 = Auto (resolved per format from CPU count), or explicit 2 / 3 / 4 / 6 / 8.
    pub workers: u8,
    pub jpeg: bool,
    pub webp: bool,
    pub png: bool,
    pub avif: bool,
    pub jxl: bool,
    pub video: bool,
}

impl Default for ConvertParallelSettings {
    fn default() -> Self {
        Self {
            workers: 0,
            jpeg: true,
            webp: true,
            png: true,
            avif: true,
            jxl: false,
            video: false,
        }
    }
}

impl ConvertParallelSettings {
    pub fn system_cores() -> usize {
        std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(4)
            .max(1)
    }

    pub fn worker_index(&self) -> i32 {
        match self.workers {
            2 => 1,
            3 => 2,
            4 => 3,
            6 => 4,
            8 => 5,
            _ => 0,
        }
    }

    pub fn workers_from_index(idx: i32) -> u8 {
        match idx {
            1 => 2,
            2 => 3,
            3 => 4,
            4 => 6,
            5 => 8,
            _ => 0,
        }
    }

    pub fn auto_photo_workers(format: PhotoFormat, cores: usize) -> usize {
        match format {
            PhotoFormat::Jpeg | PhotoFormat::Webp => (cores / 2).clamp(2, 4),
            PhotoFormat::Png => (cores / 3).clamp(2, 3),
            PhotoFormat::Avif | PhotoFormat::Jxl => 2,
        }
    }

    pub fn is_photo_enabled(&self, format: PhotoFormat) -> bool {
        match format {
            PhotoFormat::Jpeg => self.jpeg,
            PhotoFormat::Webp => self.webp,
            PhotoFormat::Png => self.png,
            PhotoFormat::Avif => self.avif,
            PhotoFormat::Jxl => self.jxl,
        }
    }

    pub fn set_photo_enabled(&mut self, format: PhotoFormat, enabled: bool) {
        match format {
            PhotoFormat::Jpeg => self.jpeg = enabled,
            PhotoFormat::Webp => self.webp = enabled,
            PhotoFormat::Png => self.png = enabled,
            PhotoFormat::Avif => self.avif = enabled,
            PhotoFormat::Jxl => self.jxl = enabled,
        }
    }

    pub fn configured_workers_if_enabled(
        &self,
        is_video: bool,
        photo_format: PhotoFormat,
        cores: usize,
    ) -> usize {
        if self.workers > 0 {
            usize::from(self.workers).clamp(2, 8)
        } else if is_video {
            2
        } else {
            Self::auto_photo_workers(photo_format, cores)
        }
    }

    pub fn effective_photo_workers(&self, format: PhotoFormat) -> usize {
        self.effective_photo_workers_for_cores(format, Self::system_cores())
    }

    pub fn effective_photo_workers_for_cores(&self, format: PhotoFormat, cores: usize) -> usize {
        if !self.is_photo_enabled(format) {
            return 1;
        }
        self.configured_workers_if_enabled(false, format, cores)
    }

    pub fn effective_video_workers(&self) -> usize {
        if !self.video {
            return 1;
        }
        self.configured_workers_if_enabled(true, PhotoFormat::Webp, Self::system_cores())
    }

    pub fn high_workers_warning(&self, cores: usize) -> Option<&'static str> {
        let any_enabled = self.jpeg || self.webp || self.png || self.avif || self.jxl || self.video;
        if any_enabled
            && (self.workers >= 6
                || (self.workers > 0 && usize::from(self.workers) > (cores / 2).max(2)))
        {
            Some(
                "High worker counts can spike RAM usage on 40+ MP photos (especially 16-bit PNG, AVIF, or JXL) and cause thread contention.",
            )
        } else {
            None
        }
    }

    pub fn jxl_warning(&self) -> Option<&'static str> {
        self.jxl.then_some(
            "JPEG XL already multithreads large photos internally. Parallel jobs can cause high memory usage on large photos with minimal speed gain.",
        )
    }

    pub fn settings_video_warning(&self) -> Option<&'static str> {
        self.video.then_some(
            "Software video encoders already saturate all CPU cores, and GPUs usually have 1–2 hardware encode engines (NVIDIA also caps concurrent NVENC sessions). Parallel videos may be slower, spike RAM, or fail.",
        )
    }

    pub fn active_convert_warning(
        &self,
        is_video_tab: bool,
        photo_format: PhotoFormat,
        video_use_hw: bool,
    ) -> Option<&'static str> {
        if is_video_tab {
            if !self.video {
                None
            } else if video_use_hw {
                Some(
                    "Most GPUs only have 1–2 hardware encode engines (and consumer NVIDIA GPUs cap concurrent NVENC sessions). Parallel video jobs may stall or fail.",
                )
            } else {
                Some(
                    "Software video encoders already use all CPU cores. Running multiple videos at once usually lowers throughput and increases RAM usage.",
                )
            }
        } else if photo_format == PhotoFormat::Jxl && self.jxl {
            self.jxl_warning()
        } else if self.is_photo_enabled(photo_format) {
            self.high_workers_warning(Self::system_cores())
        } else {
            None
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub write_metadata: bool,
    pub use_exiv2_default: bool,
    pub scan_filter: ScanFilter,
    pub auto_update_check: bool,
    pub last_update_check: Option<i64>,
    pub show_hidden_iphone_gallery: bool,
    pub last_import_dir: Option<String>,
    pub import_subfolder_mode: i32,
    pub convert_parallel: ConvertParallelSettings,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            write_metadata: false,
            use_exiv2_default: false,
            scan_filter: ScanFilter::MagicBytes,
            auto_update_check: true,
            last_update_check: None,
            show_hidden_iphone_gallery: true,
            last_import_dir: None,
            import_subfolder_mode: 0,
            convert_parallel: ConvertParallelSettings::default(),
        }
    }
}
impl Settings {
    pub fn default_exif_decoder(&self) -> ExifDecoder {
        if self.use_exiv2_default {
            ExifDecoder::Exiv2
        } else {
            ExifDecoder::Auto
        }
    }

    pub fn resolve_exif_decoder(&self, cli_override: Option<ExifDecoder>) -> ExifDecoder {
        cli_override.unwrap_or_else(|| self.default_exif_decoder())
    }

    pub fn resolve_scan_filter(&self, cli_override: Option<ScanFilter>) -> ScanFilter {
        cli_override.unwrap_or(self.scan_filter)
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read(path) {
            Ok(data) => {
                serde_json::from_slice(&data).map_err(|e| format!("Could not read settings: {e}"))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("Could not read settings: {e}")),
        }
    }
    pub fn save(&self, path: &Path) -> Result<(), String> {
        Self::load(path).map_err(|e| format!("{e}; original settings preserved"))?;
        let parent = path.parent().ok_or("Invalid settings path")?;
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let temp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::write(
            &temp,
            serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        std::fs::rename(temp, path).map_err(|e| e.to_string())
    }
}

pub(crate) fn sync_convert_parallel_settings_ui(
    w: &super::AppWindow,
    parallel: &ConvertParallelSettings,
) {
    let cores = ConvertParallelSettings::system_cores();
    w.set_convert_parallel_workers_index(parallel.worker_index());
    w.set_convert_parallel_jpeg(parallel.jpeg);
    w.set_convert_parallel_webp(parallel.webp);
    w.set_convert_parallel_png(parallel.png);
    w.set_convert_parallel_avif(parallel.avif);
    w.set_convert_parallel_jxl(parallel.jxl);
    w.set_convert_parallel_video(parallel.video);
    w.set_convert_parallel_workers_warning(
        parallel.high_workers_warning(cores).unwrap_or("").into(),
    );
    w.set_convert_parallel_jxl_warning(parallel.jxl_warning().unwrap_or("").into());
    w.set_convert_parallel_video_warning(parallel.settings_video_warning().unwrap_or("").into());
    sync_convert_active_parallel_ui(w, parallel);
}

/// Refreshes only the Convert sidebar's active-format parallel toggle & inline warning
/// without rebuilding Settings `Choice` models on slider ticks or format switches.
pub(crate) fn sync_convert_active_parallel_ui(
    w: &super::AppWindow,
    parallel: &ConvertParallelSettings,
) {
    let cores = ConvertParallelSettings::system_cores();
    let is_video_tab = w.get_convert_media_tab() == 1;
    let pfmt = PhotoFormat::from_index(w.get_convert_photo_format());
    let vcodec = crate::media::encode::VideoCodec::from_index(w.get_convert_video_codec());
    let use_hw = w.get_convert_video_use_hw();
    let enc_idx = w.get_convert_video_encoder_index();
    let effective_hw = if let Some(caps) = crate::media::encode::video::capabilities_cached() {
        let explicit_name = usize::try_from(enc_idx)
            .ok()
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| caps.encoders_for(vcodec).get(i).map(|e| e.name.as_str()))
            .unwrap_or("");
        let probe_cfg = crate::media::encode::VideoConfig {
            codec: vcodec,
            encoder: explicit_name.to_string(),
            use_hardware: use_hw,
            ..crate::media::encode::VideoConfig::default()
        };
        caps.resolve_encoder(&probe_cfg).is_ok_and(|e| e.hardware)
    } else {
        w.get_convert_video_hw_available() && use_hw
    };
    let active_enabled = if is_video_tab {
        parallel.video
    } else {
        parallel.is_photo_enabled(pfmt)
    };
    let active_workers = parallel.configured_workers_if_enabled(is_video_tab, pfmt, cores);
    let label = if active_enabled {
        format!("Encode in parallel ({active_workers} at a time)")
    } else {
        format!("Encode in parallel ({active_workers} when enabled)")
    };
    w.set_convert_active_parallel(active_enabled);
    w.set_convert_active_parallel_label(label.into());
    w.set_convert_active_parallel_warning(
        parallel
            .active_convert_warning(is_video_tab, pfmt, effective_hw)
            .unwrap_or("")
            .into(),
    );
}

pub(crate) fn wire(
    w: &super::AppWindow,
    state: &std::sync::Arc<std::sync::Mutex<super::State>>,
    operation: &std::rc::Rc<std::cell::Cell<bool>>,
) {
    use super::{
        library::{self, catalog::Edit, selection, start_scan},
        settings,
    };
    use slint::ComponentHandle;
    use std::path::PathBuf;
    let config_path = crate::paths::settings_path();
    let cli_override_label = match state.lock().unwrap().cli_exif_decoder {
        None => "",
        Some(crate::media::ExifDecoder::Auto) => "auto",
        Some(crate::media::ExifDecoder::Rust) => "exiftool-rs",
        Some(crate::media::ExifDecoder::Exiftool) => "exiftool",
        Some(crate::media::ExifDecoder::Exiv2) => "exiv2",
    };
    w.set_exif_decoder_cli_override(cli_override_label.into());
    let scan_filter_cli_label = match state.lock().unwrap().cli_scan_filter {
        None => "",
        Some(crate::media::ScanFilter::MagicBytes) => "magic-bytes",
        Some(crate::media::ScanFilter::Extension) => "extension",
    };
    w.set_scan_filter_cli_override(scan_filter_cli_label.into());
    w.set_convert_parallel_worker_options(slint::ModelRc::new(slint::VecModel::from(vec![
        slint::SharedString::from("Auto"),
        slint::SharedString::from("2"),
        slint::SharedString::from("3"),
        slint::SharedString::from("4"),
        slint::SharedString::from("6"),
        slint::SharedString::from("8"),
    ])));
    match settings::Settings::load(&config_path) {
        Ok(settings) => {
            let write_metadata = settings.write_metadata;
            let use_exiv2_default = settings.use_exiv2_default;
            let scan_by_extension = settings.scan_filter == crate::media::ScanFilter::Extension;
            let convert_parallel = settings.convert_parallel.clone();
            {
                let mut s = state.lock().unwrap();
                s.exif_decoder = settings.resolve_exif_decoder(s.cli_exif_decoder);
                s.scan_filter = settings.resolve_scan_filter(s.cli_scan_filter);
                s.settings = settings;
            }
            w.set_write_metadata(write_metadata);
            w.set_use_exiv2_default(use_exiv2_default);
            w.set_scan_by_extension(scan_by_extension);
            sync_convert_parallel_settings_ui(w, &convert_parallel);
        }
        Err(error) => {
            state.lock().unwrap().settings_load_error = true;
            sync_convert_parallel_settings_ui(w, &ConvertParallelSettings::default());
            w.set_settings_status(format!("{error}. Original file preserved; automatic updates disabled. Ratings use the default local storage until settings are repaired.").into());
        }
    }
    {
        let weak = w.as_weak();
        let state = state.clone();
        let operation = operation.clone();
        let config_path = config_path.clone();
        w.on_change_metadata_mode(move |enabled| {
            let Some(w) = weak.upgrade() else { return };
            let mut s = state.lock().unwrap();
            if s.metadata_busy || s.scanning || operation.get() {
                w.set_settings_status("Wait for the current operation to finish".into());
                return;
            }
            let settings = settings::Settings {
                write_metadata: enabled,
                ..s.settings.clone()
            };
            if let Err(error) = settings.save(&config_path) {
                w.set_settings_status(format!("Could not save settings: {error}").into());
                return;
            }
            s.settings = settings;
            s.settings_load_error = false;
            w.set_write_metadata(enabled);
            w.set_settings_status("Saved".into());
            s.edits = s
                .all
                .iter()
                .map(|e| {
                    (
                        e.path.clone(),
                        Edit::load(
                            e,
                            enabled,
                            s.edits.get(&e.path).and_then(|edit| edit.added_at),
                        ),
                    )
                })
                .collect();
            library::project(&w, &mut s);
            if let Some(entry) = s
                .active
                .as_ref()
                .and_then(|path| s.all.iter().find(|e| &e.path == path))
                .cloned()
            {
                selection(&w, &mut s, &entry);
            }
        });
    }
    {
        let weak = w.as_weak();
        let state = state.clone();
        let operation = operation.clone();
        let config_path = config_path.clone();
        w.on_change_exiv2_default(move |use_exiv2| {
            let Some(w) = weak.upgrade() else { return };
            let (cli_overridden, folder) = {
                let mut s = state.lock().unwrap();
                if s.metadata_busy || s.scanning || operation.get() {
                    w.set_metadata_settings_status(
                        "Wait for the current operation to finish".into(),
                    );
                    return;
                }
                let settings = settings::Settings {
                    use_exiv2_default: use_exiv2,
                    ..s.settings.clone()
                };
                if let Err(error) = settings.save(&config_path) {
                    w.set_metadata_settings_status(
                        format!("Could not save settings: {error}").into(),
                    );
                    return;
                }
                let cli_override = s.cli_exif_decoder;
                s.exif_decoder = settings.resolve_exif_decoder(cli_override);
                s.settings = settings;
                s.settings_load_error = false;
                (cli_override.is_some(), w.get_folder().to_string())
            };
            w.set_use_exiv2_default(use_exiv2);
            if cli_overridden {
                w.set_metadata_settings_status(
                    "Saved for future sessions (--exif-decoder overrides this session)".into(),
                );
                return;
            }
            if use_exiv2 && !crate::media::metadata::exiv2::is_available() {
                w.set_metadata_settings_status(
                    "Saved. exiv2 was not found on PATH; install exiv2 before scanning.".into(),
                );
                return;
            }
            w.set_metadata_settings_status("Saved".into());
            if !folder.is_empty() {
                start_scan(&w, PathBuf::from(folder), state.clone());
            }
        });
    }
    {
        let weak = w.as_weak();
        let state = state.clone();
        let operation = operation.clone();
        let config_path_scan = config_path.clone();
        w.on_change_scan_filter(move |by_extension| {
            let Some(w) = weak.upgrade() else { return };
            let chosen = if by_extension {
                crate::media::ScanFilter::Extension
            } else {
                crate::media::ScanFilter::MagicBytes
            };
            let (cli_overridden, folder) = {
                let mut s = state.lock().unwrap();
                if s.metadata_busy || s.scanning || operation.get() {
                    w.set_scan_filter_settings_status(
                        "Wait for the current operation to finish".into(),
                    );
                    return;
                }
                let settings = settings::Settings {
                    scan_filter: chosen,
                    ..s.settings.clone()
                };
                if let Err(error) = settings.save(&config_path_scan) {
                    w.set_scan_filter_settings_status(
                        format!("Could not save settings: {error}").into(),
                    );
                    return;
                }
                let cli_override = s.cli_scan_filter;
                s.scan_filter = settings.resolve_scan_filter(cli_override);
                s.settings = settings;
                s.settings_load_error = false;
                (cli_override.is_some(), w.get_folder().to_string())
            };
            w.set_scan_by_extension(by_extension);
            if cli_overridden {
                w.set_scan_filter_settings_status(
                    "Saved for future sessions (--scan-filter overrides this session)".into(),
                );
                return;
            }
            w.set_scan_filter_settings_status("Saved".into());
            if !folder.is_empty() {
                start_scan(&w, PathBuf::from(folder), state.clone());
            }
        });
    }
    // Convert & Compress parallel worker count
    {
        let weak = w.as_weak();
        let state = state.clone();
        let config_path_p = config_path.clone();
        w.on_change_convert_parallel_workers(move |idx| {
            let Some(w) = weak.upgrade() else { return };
            let mut s = state.lock().unwrap();
            let mut next = s.settings.clone();
            next.convert_parallel.workers = ConvertParallelSettings::workers_from_index(idx);
            if let Err(error) = next.save(&config_path_p) {
                let current = s.settings.convert_parallel.clone();
                drop(s);
                sync_convert_parallel_settings_ui(&w, &current);
                w.set_convert_parallel_settings_status(
                    format!("Could not save settings: {error}").into(),
                );
                return;
            }
            let parallel = next.convert_parallel.clone();
            s.settings = next;
            s.settings_load_error = false;
            drop(s);
            sync_convert_parallel_settings_ui(&w, &parallel);
            w.set_convert_parallel_settings_status("Saved".into());
        });
    }
    // Convert & Compress per-format parallel toggles ("jpeg", "webp", "png", "avif", "jxl", "video")
    {
        let weak = w.as_weak();
        let state = state.clone();
        let config_path_p = config_path.clone();
        w.on_change_convert_parallel_format(move |kind, enabled| {
            let Some(w) = weak.upgrade() else { return };
            let mut s = state.lock().unwrap();
            let mut next = s.settings.clone();
            match kind.as_str() {
                "jpeg" => next.convert_parallel.jpeg = enabled,
                "webp" => next.convert_parallel.webp = enabled,
                "png" => next.convert_parallel.png = enabled,
                "avif" => next.convert_parallel.avif = enabled,
                "jxl" => next.convert_parallel.jxl = enabled,
                "video" => next.convert_parallel.video = enabled,
                _ => return,
            }
            if let Err(error) = next.save(&config_path_p) {
                let current = s.settings.convert_parallel.clone();
                drop(s);
                sync_convert_parallel_settings_ui(&w, &current);
                w.set_convert_parallel_settings_status(
                    format!("Could not save settings: {error}").into(),
                );
                return;
            }
            let parallel = next.convert_parallel.clone();
            s.settings = next;
            s.settings_load_error = false;
            drop(s);
            sync_convert_parallel_settings_ui(&w, &parallel);
            w.set_convert_parallel_settings_status("Saved".into());
        });
    }
    // Reset Convert & Compress parallel settings to defaults
    {
        let weak = w.as_weak();
        let state = state.clone();
        let config_path_p = config_path.clone();
        w.on_reset_convert_parallel_defaults(move || {
            let Some(w) = weak.upgrade() else { return };
            let mut s = state.lock().unwrap();
            let mut next = s.settings.clone();
            next.convert_parallel = ConvertParallelSettings::default();
            if let Err(error) = next.save(&config_path_p) {
                let current = s.settings.convert_parallel.clone();
                drop(s);
                sync_convert_parallel_settings_ui(&w, &current);
                w.set_convert_parallel_settings_status(
                    format!("Could not save settings: {error}").into(),
                );
                return;
            }
            let parallel = next.convert_parallel.clone();
            s.settings = next;
            s.settings_load_error = false;
            drop(s);
            sync_convert_parallel_settings_ui(&w, &parallel);
            w.set_convert_parallel_settings_status("Reset to defaults".into());
        });
    }
    // Quick toggle directly from the Convert sidebar for the active format/tab
    {
        let weak = w.as_weak();
        let state = state.clone();
        w.on_convert_toggle_active_parallel(move |enabled| {
            let Some(w) = weak.upgrade() else { return };
            let is_video_tab = w.get_convert_media_tab() == 1;
            let pfmt = PhotoFormat::from_index(w.get_convert_photo_format());
            let mut s = state.lock().unwrap();
            let mut next = s.settings.clone();
            if is_video_tab {
                next.convert_parallel.video = enabled;
            } else {
                next.convert_parallel.set_photo_enabled(pfmt, enabled);
            }
            match next.save(&config_path) {
                Ok(()) => {
                    let parallel = next.convert_parallel.clone();
                    s.settings = next;
                    s.settings_load_error = false;
                    drop(s);
                    sync_convert_parallel_settings_ui(&w, &parallel);
                }
                Err(error) => {
                    let current = s.settings.convert_parallel.clone();
                    drop(s);
                    sync_convert_parallel_settings_ui(&w, &current);
                    super::library::actions::notice(
                        &w,
                        Err(format!("Could not save settings: {error}")),
                    );
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_settings_enable_updates_and_preserve_preferences() {
        let settings: Settings = serde_json::from_str(r#"{"write_metadata":true}"#).unwrap();
        assert!(settings.write_metadata);
        assert!(!settings.use_exiv2_default);
        assert_eq!(settings.scan_filter, ScanFilter::MagicBytes);
        assert!(settings.auto_update_check);
        assert_eq!(settings.last_update_check, None);
        let settings = Settings {
            auto_update_check: false,
            last_update_check: Some(123),
            use_exiv2_default: true,
            scan_filter: ScanFilter::Extension,
            ..settings
        };
        let restored: Settings =
            serde_json::from_slice(&serde_json::to_vec(&settings).unwrap()).unwrap();
        assert!(!restored.auto_update_check);
        assert_eq!(restored.last_update_check, Some(123));
        assert!(restored.write_metadata);
        assert!(restored.use_exiv2_default);
        assert_eq!(restored.scan_filter, ScanFilter::Extension);
        assert_eq!(
            restored.convert_parallel,
            ConvertParallelSettings::default()
        );
    }

    #[test]
    fn convert_parallel_defaults_resolution_and_warnings() {
        let mut p = ConvertParallelSettings::default();
        assert!(p.jpeg && p.webp && p.png && p.avif);
        assert!(!p.jxl && !p.video);
        assert_eq!(p.effective_photo_workers_for_cores(PhotoFormat::Webp, 8), 4);
        assert_eq!(p.effective_photo_workers_for_cores(PhotoFormat::Png, 8), 2);
        assert_eq!(p.effective_photo_workers_for_cores(PhotoFormat::Avif, 8), 2);
        assert_eq!(p.effective_photo_workers_for_cores(PhotoFormat::Jxl, 8), 1);
        assert_eq!(p.effective_video_workers(), 1);
        assert!(p.jxl_warning().is_none());
        assert!(p.settings_video_warning().is_none());
        assert!(p.high_workers_warning(8).is_none());

        p.jxl = true;
        p.video = true;
        p.workers = 6;
        assert_eq!(p.effective_photo_workers_for_cores(PhotoFormat::Jxl, 8), 6);
        assert_eq!(p.effective_video_workers(), 6);
        assert!(p.jxl_warning().is_some());
        assert!(p.settings_video_warning().is_some());
        assert!(p.high_workers_warning(8).is_some());
        assert!(
            p.active_convert_warning(true, PhotoFormat::Webp, true)
                .unwrap()
                .contains("hardware encode engines")
        );
        assert!(
            p.active_convert_warning(true, PhotoFormat::Webp, false)
                .unwrap()
                .contains("CPU cores")
        );
    }
    #[test]
    fn defaults_and_saved_preference_survive_reload() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("app/settings.json");
        assert!(!Settings::load(&p).unwrap().write_metadata);
        assert!(!Settings::load(&p).unwrap().use_exiv2_default);
        assert_eq!(
            Settings::load(&p).unwrap().scan_filter,
            ScanFilter::MagicBytes
        );
        Settings {
            write_metadata: true,
            use_exiv2_default: true,
            scan_filter: ScanFilter::Extension,
            ..Settings::default()
        }
        .save(&p)
        .unwrap();
        let loaded = Settings::load(&p).unwrap();
        assert!(loaded.write_metadata);
        assert!(loaded.use_exiv2_default);
        assert_eq!(loaded.scan_filter, ScanFilter::Extension);
        Settings::default().save(&p).unwrap();
        assert!(!Settings::load(&p).unwrap().write_metadata);
        assert!(!Settings::load(&p).unwrap().use_exiv2_default);
        assert_eq!(
            Settings::load(&p).unwrap().scan_filter,
            ScanFilter::MagicBytes
        );
        std::fs::write(&p, "broken").unwrap();
        assert!(Settings::load(&p).is_err());
        assert!(Settings::default().save(&p).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "broken");
    }

    #[test]
    fn cli_exif_decoder_overrides_saved_default() {
        let default_settings = Settings::default();
        assert_eq!(
            default_settings.resolve_exif_decoder(None),
            ExifDecoder::Auto
        );
        assert_eq!(
            default_settings.resolve_exif_decoder(Some(ExifDecoder::Exiv2)),
            ExifDecoder::Exiv2
        );

        let exiv2_settings = Settings {
            use_exiv2_default: true,
            ..Settings::default()
        };
        assert_eq!(
            exiv2_settings.resolve_exif_decoder(None),
            ExifDecoder::Exiv2
        );
        assert_eq!(
            exiv2_settings.resolve_exif_decoder(Some(ExifDecoder::Auto)),
            ExifDecoder::Auto
        );
        assert_eq!(
            exiv2_settings.resolve_exif_decoder(Some(ExifDecoder::Rust)),
            ExifDecoder::Rust
        );
        assert_eq!(
            exiv2_settings.resolve_exif_decoder(Some(ExifDecoder::Exiftool)),
            ExifDecoder::Exiftool
        );
    }

    #[test]
    fn cli_scan_filter_overrides_saved_default() {
        let default_settings = Settings::default();
        assert_eq!(
            default_settings.resolve_scan_filter(None),
            ScanFilter::MagicBytes
        );
        assert_eq!(
            default_settings.resolve_scan_filter(Some(ScanFilter::Extension)),
            ScanFilter::Extension
        );

        let ext_settings = Settings {
            scan_filter: ScanFilter::Extension,
            ..Settings::default()
        };
        assert_eq!(
            ext_settings.resolve_scan_filter(None),
            ScanFilter::Extension
        );
        assert_eq!(
            ext_settings.resolve_scan_filter(Some(ScanFilter::MagicBytes)),
            ScanFilter::MagicBytes
        );
    }
}
