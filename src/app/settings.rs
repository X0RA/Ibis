use crate::media::{ExifDecoder, ScanFilter};
use serde::{Deserialize, Serialize};
use std::path::Path;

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
    match settings::Settings::load(&config_path) {
        Ok(settings) => {
            let write_metadata = settings.write_metadata;
            let use_exiv2_default = settings.use_exiv2_default;
            let scan_by_extension = settings.scan_filter == crate::media::ScanFilter::Extension;
            {
                let mut s = state.lock().unwrap();
                s.exif_decoder = settings.resolve_exif_decoder(s.cli_exif_decoder);
                s.scan_filter = settings.resolve_scan_filter(s.cli_scan_filter);
                s.settings = settings;
            }
            w.set_write_metadata(write_metadata);
            w.set_use_exiv2_default(use_exiv2_default);
            w.set_scan_by_extension(scan_by_extension);
        }
        Err(error) => {
            state.lock().unwrap().settings_load_error = true;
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
                if let Err(error) = settings.save(&config_path) {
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
