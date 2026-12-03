//! Persistent conversion presets and last-used configuration (`convert_presets.json`).
use super::{
    AudioMode, OutputConfig, OutputMode, PhotoConfig, PhotoFormat, SpeedPreset, VideoCodec,
    VideoConfig, VideoContainer,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const MAX_RECENT_FOLDERS: usize = 6;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PresetKind {
    Photo,
    Video,
    #[default]
    Both,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedPreset {
    pub id: String,
    pub name: String,
    pub kind: PresetKind,
    pub builtin: bool,
    pub photo: PhotoConfig,
    pub video: VideoConfig,
}

impl Default for SavedPreset {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            kind: PresetKind::Both,
            builtin: false,
            photo: PhotoConfig::default(),
            video: VideoConfig::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConvertPresetStore {
    pub version: u32,
    pub last_photo: PhotoConfig,
    pub last_video: VideoConfig,
    pub last_output: OutputConfig,
    pub recent_destinations: Vec<PathBuf>,
    pub presets: Vec<SavedPreset>,
}

impl Default for ConvertPresetStore {
    fn default() -> Self {
        Self {
            version: 1,
            last_photo: PhotoConfig::default(),
            last_video: VideoConfig::default(),
            last_output: OutputConfig::default(),
            recent_destinations: Vec::new(),
            presets: Vec::new(),
        }
    }
}

pub fn presets_path() -> PathBuf {
    crate::paths::config_dir().join("convert_presets.json")
}

/// Built-in read-only presets covering sensible defaults for photos & videos.
pub fn builtin_presets() -> Vec<SavedPreset> {
    vec![
        SavedPreset {
            id: "builtin-webp-balanced".into(),
            name: "Balanced WebP".into(),
            kind: PresetKind::Photo,
            builtin: true,
            photo: PhotoConfig {
                format: PhotoFormat::Webp,
                quality: 82,
                speed: SpeedPreset::Balanced,
                webp_sharp_yuv: true,
                ..PhotoConfig::default()
            },
            video: VideoConfig::default(),
        },
        SavedPreset {
            id: "builtin-avif-compact".into(),
            name: "Compact AVIF".into(),
            kind: PresetKind::Photo,
            builtin: true,
            photo: PhotoConfig {
                format: PhotoFormat::Avif,
                quality: 74,
                speed: SpeedPreset::Balanced,
                ..PhotoConfig::default()
            },
            video: VideoConfig::default(),
        },
        SavedPreset {
            id: "builtin-jxl-archival".into(),
            name: "Archival JPEG XL".into(),
            kind: PresetKind::Photo,
            builtin: true,
            photo: PhotoConfig {
                format: PhotoFormat::Jxl,
                quality: 88,
                speed: SpeedPreset::Balanced,
                jxl_lossless_jpeg: true,
                ..PhotoConfig::default()
            },
            video: VideoConfig::default(),
        },
        SavedPreset {
            id: "builtin-jpeg-compat".into(),
            name: "Compatible JPEG".into(),
            kind: PresetKind::Photo,
            builtin: true,
            photo: PhotoConfig {
                format: PhotoFormat::Jpeg,
                quality: 86,
                speed: SpeedPreset::Balanced,
                jpeg_progressive: true,
                ..PhotoConfig::default()
            },
            video: VideoConfig::default(),
        },
        SavedPreset {
            id: "builtin-png-lossless".into(),
            name: "Optimized PNG".into(),
            kind: PresetKind::Photo,
            builtin: true,
            photo: PhotoConfig {
                format: PhotoFormat::Png,
                quality: 100,
                lossless: true,
                speed: SpeedPreset::Balanced,
                ..PhotoConfig::default()
            },
            video: VideoConfig::default(),
        },
        SavedPreset {
            id: "builtin-hevc-balanced".into(),
            name: "Balanced H.265 (MP4)".into(),
            kind: PresetKind::Video,
            builtin: true,
            photo: PhotoConfig::default(),
            video: VideoConfig {
                codec: VideoCodec::H265,
                container: VideoContainer::Mp4,
                quality: 72,
                speed: SpeedPreset::Balanced,
                audio_mode: AudioMode::AutoCopy,
                ..VideoConfig::default()
            },
        },
        SavedPreset {
            id: "builtin-h264-compat".into(),
            name: "Compatible H.264 (MP4)".into(),
            kind: PresetKind::Video,
            builtin: true,
            photo: PhotoConfig::default(),
            video: VideoConfig {
                codec: VideoCodec::H264,
                container: VideoContainer::Mp4,
                quality: 75,
                speed: SpeedPreset::Balanced,
                audio_mode: AudioMode::AutoCopy,
                ..VideoConfig::default()
            },
        },
        SavedPreset {
            id: "builtin-av1-compact".into(),
            name: "Compact AV1 (MP4)".into(),
            kind: PresetKind::Video,
            builtin: true,
            photo: PhotoConfig::default(),
            video: VideoConfig {
                codec: VideoCodec::Av1,
                container: VideoContainer::Mp4,
                quality: 70,
                speed: SpeedPreset::Balanced,
                audio_mode: AudioMode::AutoCopy,
                ..VideoConfig::default()
            },
        },
        SavedPreset {
            id: "builtin-vp9-webm".into(),
            name: "WebM VP9".into(),
            kind: PresetKind::Video,
            builtin: true,
            photo: PhotoConfig::default(),
            video: VideoConfig {
                codec: VideoCodec::Vp9,
                container: VideoContainer::Webm,
                quality: 70,
                speed: SpeedPreset::Balanced,
                audio_mode: AudioMode::Opus,
                ..VideoConfig::default()
            },
        },
    ]
}

impl ConvertPresetStore {
    pub fn load(path: &Path) -> Result<Self, String> {
        let mut store: Self = match std::fs::read(path) {
            Ok(data) => serde_json::from_slice(&data)
                .map_err(|e| format!("Could not parse convert_presets.json: {e}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(format!("Could not read convert_presets.json: {e}")),
        };
        // Safety: never auto-restore permanent immediate deletion across sessions.
        if store.last_output.mode == OutputMode::InPlaceDelete {
            store.last_output.mode = OutputMode::SaveToFolder;
        }
        // Normalize user presets as non-builtin.
        for preset in &mut store.presets {
            preset.builtin = false;
        }
        Ok(store)
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let parent = path.parent().ok_or("Invalid preset config path")?;
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let mut sanitized = self.clone();
        if sanitized.last_output.mode == OutputMode::InPlaceDelete {
            sanitized.last_output.mode = OutputMode::SaveToFolder;
        }
        sanitized.recent_destinations.truncate(MAX_RECENT_FOLDERS);
        let temp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        let bytes = serde_json::to_vec_pretty(&sanitized).map_err(|e| e.to_string())?;
        std::fs::write(&temp, bytes).map_err(|e| e.to_string())?;
        std::fs::rename(temp, path).map_err(|e| e.to_string())
    }

    pub fn all_presets(&self) -> Vec<SavedPreset> {
        let mut list = builtin_presets();
        list.extend(self.presets.iter().cloned());
        list
    }

    pub fn upsert_user_preset(
        &mut self,
        name: &str,
        kind: PresetKind,
        photo: PhotoConfig,
        video: VideoConfig,
    ) -> Result<String, String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err("Preset name cannot be empty".into());
        }
        if let Some(existing) = self
            .presets
            .iter_mut()
            .find(|p| p.name.eq_ignore_ascii_case(trimmed))
        {
            existing.name = trimmed.to_string();
            existing.kind = kind;
            existing.photo = photo;
            existing.video = video;
            return Ok(existing.id.clone());
        }
        let id = format!(
            "user-{}-{}",
            chrono::Utc::now().timestamp_millis(),
            self.presets.len()
        );
        self.presets.push(SavedPreset {
            id: id.clone(),
            name: trimmed.to_string(),
            kind,
            builtin: false,
            photo,
            video,
        });
        Ok(id)
    }

    pub fn delete_user_preset(&mut self, id: &str) -> bool {
        let before = self.presets.len();
        self.presets.retain(|p| p.id != id);
        self.presets.len() != before
    }

    pub fn record_recent_destination(&mut self, dir: PathBuf) {
        if dir.as_os_str().is_empty() {
            return;
        }
        self.recent_destinations.retain(|p| p != &dir);
        self.recent_destinations.insert(0, dir);
        self.recent_destinations.truncate(MAX_RECENT_FOLDERS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_presets_and_never_persists_permanent_delete_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("convert_presets.json");

        let mut store = ConvertPresetStore::default();
        store.last_output.mode = OutputMode::InPlaceDelete;
        store.record_recent_destination(PathBuf::from("/exports/web"));
        let id = store
            .upsert_user_preset(
                "My Archival AVIF",
                PresetKind::Photo,
                PhotoConfig {
                    format: PhotoFormat::Avif,
                    quality: 80,
                    ..PhotoConfig::default()
                },
                VideoConfig::default(),
            )
            .unwrap();
        store.save(&path).unwrap();

        let loaded = ConvertPresetStore::load(&path).unwrap();
        assert_eq!(loaded.last_output.mode, OutputMode::SaveToFolder);
        assert_eq!(loaded.presets.len(), 1);
        assert_eq!(loaded.presets[0].id, id);
        assert_eq!(loaded.presets[0].photo.format, PhotoFormat::Avif);
        assert_eq!(
            loaded.recent_destinations,
            vec![PathBuf::from("/exports/web")]
        );
    }
}
