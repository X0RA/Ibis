//! Batch conversion planning: pair expansion, deduplication, skip detection, and path reservation.
use crate::app::library::catalog::Edit;
use crate::media::{
    ImageEntry,
    decoder::is_raw,
    encode::{
        CollisionPolicy, OutputConfig, PairConvertMode, PhotoConfig, PhotoFormat, ResizeMode,
        VideoConfig, is_high_bit_depth_photo, unsupported_photo_reason,
    },
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub struct PlannedConvertItem {
    pub entry: ImageEntry,
    pub edit: Edit,
    pub target: PathBuf,
    pub original_size: u64,
    pub same_path_replace: bool,
    pub skip_reason: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ConvertPlan {
    pub items: Vec<PlannedConvertItem>,
    pub photo_count: usize,
    pub video_count: usize,
    pub skipped_preflight: usize,
    pub has_pairs: bool,
    pub has_raw_inputs: bool,
    pub has_high_bit_depth_inputs: bool,
    pub total_input_bytes: u64,
}

impl ConvertPlan {
    pub fn actionable_count(&self) -> usize {
        self.items
            .iter()
            .filter(|i| i.skip_reason.is_none())
            .count()
    }
}

/// Normalizes a path key for case-insensitive collision checks across batch reservations.
fn path_key(path: &Path) -> String {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        path.to_string_lossy().to_lowercase()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        path.to_string_lossy().into_owned()
    }
}

/// Checks whether `candidate` refers to the exact same existing file on disk as `source`
/// (handles case-insensitive macOS/Windows without falsely aliasing `IMG.JPG` and `IMG.jpg`
/// on case-sensitive volumes).
fn is_same_existing_file(source: &Path, candidate: &Path) -> bool {
    if source == candidate {
        return true;
    }
    if !crate::fileops::path_exists(candidate) {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(a), Ok(b)) = (
            std::fs::symlink_metadata(source),
            std::fs::symlink_metadata(candidate),
        ) {
            // Require nlink == 1 so two distinct hard links (e.g. photo.jpeg and photo.jpg
            // sharing an inode on a case-sensitive volume) are never aliased as one path.
            return a.nlink() == 1 && a.dev() == b.dev() && a.ino() == b.ino();
        }
    }
    match (
        std::fs::canonicalize(source),
        std::fs::canonicalize(candidate),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn live_probe_key(entry: &ImageEntry) -> Option<(PathBuf, u64, i128, u64)> {
    if let Ok(m) = std::fs::metadata(&entry.path)
        && let Some(mt) = crate::media::mtime_nanos(&m)
    {
        return Some((
            entry.path.clone(),
            m.len(),
            mt,
            crate::media::scanner::file_change_stamp(&m),
        ));
    }
    match (entry.file_size, entry.mtime_ns) {
        (Some(sz), Some(mt)) => Some((entry.path.clone(), sz, mt, 0)),
        _ => None,
    }
}

/// Builds a complete physical conversion plan from selected paths, reserving all batch inputs
/// and outputs up front so siblings (e.g. an unselected JPEG partner) are never silently clobbered.
fn cached_photo_inspection(entry: &ImageEntry) -> Option<String> {
    use std::sync::{Mutex, OnceLock};
    type Key = (PathBuf, u64, i128, u64);
    static CACHE: OnceLock<Mutex<HashMap<Key, Option<String>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));

    let key = live_probe_key(entry);
    if let Some(ref k) = key
        && let Some(hit) = cache.lock().unwrap().get(k).cloned()
    {
        return hit;
    }
    let reason = unsupported_photo_reason(entry);
    if let Some(k) = key {
        let mut guard = cache.lock().unwrap();
        if guard.len() > 20_000 {
            guard.clear();
        }
        guard.insert(k, reason.clone());
    }
    reason
}

fn cached_is_high_bit_depth(entry: &ImageEntry) -> bool {
    use std::sync::{Mutex, OnceLock};
    type Key = (PathBuf, u64, i128, u64);
    static CACHE: OnceLock<Mutex<HashMap<Key, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));

    let key = live_probe_key(entry);
    if let Some(ref k) = key
        && let Some(&hit) = cache.lock().unwrap().get(k)
    {
        return hit;
    }
    let hbd = is_high_bit_depth_photo(&entry.path, &entry.format);
    if let Some(k) = key {
        let mut guard = cache.lock().unwrap();
        if guard.len() > 20_000 {
            guard.clear();
        }
        guard.insert(k, hbd);
    }
    hbd
}

#[allow(clippy::too_many_arguments)]
pub fn build_plan(
    selected_paths: &[PathBuf],
    all_entries: &[ImageEntry],
    edits: &HashMap<PathBuf, Edit>,
    pairs: &HashMap<PathBuf, PathBuf>,
    pair_files_enabled: bool,
    source_root: &Path,
    photo_cfg: &PhotoConfig,
    video_cfg: &VideoConfig,
    output_cfg: &OutputConfig,
    include_photos: bool,
    include_videos: bool,
) -> ConvertPlan {
    let by_path: HashMap<&Path, &ImageEntry> =
        all_entries.iter().map(|e| (e.path.as_path(), e)).collect();

    let mut has_pairs = false;
    let mut expanded: Vec<&ImageEntry> = Vec::new();
    let mut seen_inputs: HashSet<PathBuf> = HashSet::new();
    let mut reserved_outputs: HashSet<String> = HashSet::new();

    for path in selected_paths {
        let Some(&entry) = by_path.get(path.as_path()) else {
            continue;
        };
        if !entry.video
            && pair_files_enabled
            && let Some(partner_path) = pairs.get(&entry.path)
            && let Some(&partner) = by_path.get(partner_path.as_path())
        {
            has_pairs = true;
            let (raw_entry, jpg_entry) = if is_raw(&entry.format) {
                (entry, partner)
            } else {
                (partner, entry)
            };
            let chosen: Vec<&ImageEntry> = match output_cfg.pair_mode {
                PairConvertMode::JpegOnly => {
                    reserved_outputs.insert(path_key(&raw_entry.path));
                    vec![jpg_entry]
                }
                PairConvertMode::RawOnly => {
                    reserved_outputs.insert(path_key(&jpg_entry.path));
                    vec![raw_entry]
                }
                PairConvertMode::Both => vec![jpg_entry, raw_entry],
            };
            for item in chosen {
                if seen_inputs.insert(item.path.clone()) {
                    expanded.push(item);
                }
            }
            continue;
        }
        if seen_inputs.insert(entry.path.clone()) {
            expanded.push(entry);
        }
    }

    let mut stem_counts: HashMap<(PathBuf, String, String), usize> = HashMap::new();

    // First pass: determine each item's destination directory and target extension to spot
    // intra-batch stem collisions (e.g. PairConvertMode::Both turning IMG_001.JPG & IMG_001.RAF into .avif).
    struct PreliminaryItem<'a> {
        entry: &'a ImageEntry,
        edit: Edit,
        target_dir: PathBuf,
        target_ext: String,
        direct_same_path: bool,
        skip_reason: Option<String>,
    }

    let mut preliminary: Vec<PreliminaryItem<'_>> = Vec::with_capacity(expanded.len());

    for entry in expanded {
        let edit = edits.get(&entry.path).cloned().unwrap_or_default();
        let mut skip_reason = None;

        if entry.video && !include_videos {
            skip_reason = Some("Videos excluded".into());
        } else if !entry.video && !include_photos {
            skip_reason = Some("Photos excluded".into());
        } else if !entry.video {
            if let Some(reason) = cached_photo_inspection(entry) {
                skip_reason = Some(reason);
            } else if output_cfg.skip_same_format && photo_cfg.format.matches_entry(entry) {
                skip_reason = Some(format!("Already {}", photo_cfg.format.label()));
            }
        } else {
            let eff_container = if video_cfg
                .codec
                .compatible_with_container(video_cfg.container)
            {
                video_cfg.container
            } else {
                video_cfg.codec.default_container()
            };
            if output_cfg.skip_same_format
                && entry
                    .path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case(eff_container.extension()))
            {
                let codec_matches = entry
                    .metadata
                    .get("VideoCodec")
                    .or_else(|| entry.metadata.get("CompressorID"))
                    .and_then(|v| v.as_str())
                    .is_some_and(|c| {
                        let c = c.to_ascii_lowercase();
                        match video_cfg.codec {
                            crate::media::encode::VideoCodec::H265 => {
                                c.contains("hevc") || c.contains("hvc1") || c.contains("h265")
                            }
                            crate::media::encode::VideoCodec::H264 => {
                                c.contains("avc") || c.contains("h264")
                            }
                            crate::media::encode::VideoCodec::Av1 => {
                                c.contains("av01") || c.contains("av1")
                            }
                            crate::media::encode::VideoCodec::Vp9 => {
                                c.contains("vp9") || c.contains("vp09")
                            }
                        }
                    });
                if codec_matches {
                    skip_reason = Some(format!("Already {}", video_cfg.codec.label()));
                }
            }
        }

        let target_ext = if entry.video {
            let c = if video_cfg
                .codec
                .compatible_with_container(video_cfg.container)
            {
                video_cfg.container
            } else {
                video_cfg.codec.default_container()
            };
            c.extension().to_string()
        } else {
            photo_cfg.format.extension().to_string()
        };

        let target_dir = target_directory_for(entry, source_root, output_cfg);
        let stem = entry
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "file".into());

        let default_candidate = target_dir.join(format!("{stem}.{target_ext}"));
        let direct_same_path =
            output_cfg.mode.is_in_place() && is_same_existing_file(&entry.path, &default_candidate);

        if skip_reason.is_none() {
            *stem_counts
                .entry((target_dir.clone(), stem.to_lowercase(), target_ext.clone()))
                .or_default() += 1;
        }

        preliminary.push(PreliminaryItem {
            entry,
            edit,
            target_dir,
            target_ext,
            direct_same_path,
            skip_reason,
        });
    }

    let mut plan = ConvertPlan {
        has_pairs,
        ..ConvertPlan::default()
    };

    for PreliminaryItem {
        entry,
        edit,
        target_dir,
        target_ext,
        direct_same_path,
        mut skip_reason,
    } in preliminary
    {
        let original_size = entry
            .file_size
            .or_else(|| std::fs::metadata(&entry.path).map(|m| m.len()).ok())
            .unwrap_or(0);
        let stem = entry
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "file".into());

        let collides_in_batch = stem_counts
            .get(&(target_dir.clone(), stem.to_lowercase(), target_ext.clone()))
            .copied()
            .unwrap_or(0)
            > 1;

        let (base_name, mut candidate, same_path_replace) = if direct_same_path {
            // Preserve exact original filename & casing so case-insensitive filesystems never
            // diverge from Ibis's path-hashed records, and so a same-path item isn't renamed
            // when another format with the same stem (e.g. a.png alongside a.jpg) is in the batch.
            let name = entry
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| format!("{stem}.{target_ext}"));
            (name, entry.path.clone(), true)
        } else {
            let base = if collides_in_batch {
                let src_ext = entry
                    .path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("src")
                    .to_ascii_uppercase();
                format!("{stem}_{src_ext}.{target_ext}")
            } else {
                format!("{stem}.{target_ext}")
            };
            let cand = target_dir.join(&base);
            let same = output_cfg.mode.is_in_place() && is_same_existing_file(&entry.path, &cand);
            if same {
                (base, entry.path.clone(), true)
            } else {
                (base, cand, false)
            }
        };

        if skip_reason.is_none() && !same_path_replace {
            let key = path_key(&candidate);
            let hits_source_in_save_mode =
                !output_cfg.mode.is_in_place() && is_same_existing_file(&entry.path, &candidate);
            if reserved_outputs.contains(&key) || hits_source_in_save_mode {
                if output_cfg.collision == CollisionPolicy::Skip {
                    skip_reason = Some("Destination collision (skipped)".into());
                } else {
                    candidate = next_unreserved_path(&target_dir, &base_name, &reserved_outputs);
                }
            }
            if skip_reason.is_none() {
                reserved_outputs.insert(path_key(&candidate));
            }
        } else if skip_reason.is_none() {
            reserved_outputs.insert(path_key(&candidate));
        }

        if skip_reason.is_some() {
            plan.skipped_preflight += 1;
        } else {
            if entry.video {
                plan.video_count += 1;
            } else {
                plan.photo_count += 1;
                if is_raw(&entry.format) {
                    plan.has_raw_inputs = true;
                } else if !plan.has_high_bit_depth_inputs
                    && (photo_cfg.format != PhotoFormat::Png
                        || photo_cfg.resize_mode != ResizeMode::None)
                    && cached_is_high_bit_depth(entry)
                {
                    plan.has_high_bit_depth_inputs = true;
                }
            }
            plan.total_input_bytes = plan.total_input_bytes.saturating_add(original_size);
        }

        plan.items.push(PlannedConvertItem {
            entry: entry.clone(),
            edit,
            target: candidate,
            original_size,
            same_path_replace,
            skip_reason,
        });
    }

    plan
}

fn target_directory_for(
    entry: &ImageEntry,
    source_root: &Path,
    output_cfg: &OutputConfig,
) -> PathBuf {
    if output_cfg.mode.is_in_place() {
        return entry
            .path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
    }
    let dest = if output_cfg.destination.as_os_str().is_empty() {
        entry
            .path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    } else {
        output_cfg.destination.clone()
    };
    if output_cfg.preserve_subfolders
        && !source_root.as_os_str().is_empty()
        && let Ok(rel) = entry.path.strip_prefix(source_root)
        && let Some(rel_parent) = rel.parent()
        && !rel_parent.as_os_str().is_empty()
    {
        return dest.join(rel_parent);
    }
    dest
}

fn next_unreserved_path(dir: &Path, file_name: &str, reserved: &HashSet<String>) -> PathBuf {
    let (stem, ext) = crate::fileops::split_stem_ext(file_name);
    for n in 1u64.. {
        let name =
            crate::fileops::format_suffixed_name(stem, ext, n, crate::fileops::SuffixStyle::Dash);
        let candidate = dir.join(&name);
        if !reserved.contains(&path_key(&candidate)) && !crate::fileops::path_exists(&candidate) {
            return candidate;
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::encode::{OutputMode, PhotoFormat};

    fn entry(path: &str, format: &str, video: bool) -> ImageEntry {
        ImageEntry {
            path: PathBuf::from(path),
            format: format.into(),
            orientation: 1,
            video,
            date: None,
            metadata: std::sync::Arc::new(serde_json::json!({})),
            source: "test",
            file_size: None,
            mtime_ns: None,
        }
    }

    #[test]
    fn pair_mode_defaults_to_jpeg_only_and_disambiguates_both() {
        let jpg = entry("/shoot/IMG_001.JPG", "JPEG", false);
        let raw = entry("/shoot/IMG_001.RAF", "RAF", false);
        let all = vec![jpg.clone(), raw.clone()];
        let mut pairs = HashMap::new();
        pairs.insert(jpg.path.clone(), raw.path.clone());
        pairs.insert(raw.path.clone(), jpg.path.clone());

        let photo_cfg = PhotoConfig {
            format: PhotoFormat::Avif,
            ..PhotoConfig::default()
        };
        let video_cfg = VideoConfig::default();

        // Default: JpegOnly
        let out_default = OutputConfig {
            mode: OutputMode::SaveToFolder,
            destination: PathBuf::from("/out"),
            ..OutputConfig::default()
        };
        let plan = build_plan(
            std::slice::from_ref(&jpg.path),
            &all,
            &HashMap::new(),
            &pairs,
            true,
            Path::new("/shoot"),
            &photo_cfg,
            &video_cfg,
            &out_default,
            true,
            true,
        );
        assert!(plan.has_pairs);
        assert_eq!(plan.photo_count, 1);
        assert_eq!(plan.items[0].entry.path, jpg.path);
        assert_eq!(plan.items[0].target, PathBuf::from("/out/IMG_001.avif"));

        // Both: disambiguates colliding stems with _JPG / _RAF
        let out_both = OutputConfig {
            pair_mode: PairConvertMode::Both,
            ..out_default
        };
        let plan_both = build_plan(
            std::slice::from_ref(&jpg.path),
            &all,
            &HashMap::new(),
            &pairs,
            true,
            Path::new("/shoot"),
            &photo_cfg,
            &video_cfg,
            &out_both,
            true,
            true,
        );
        assert_eq!(plan_both.photo_count, 2);
        let targets: Vec<_> = plan_both.items.iter().map(|i| i.target.clone()).collect();
        assert_eq!(
            targets,
            vec![
                PathBuf::from("/out/IMG_001_JPG.avif"),
                PathBuf::from("/out/IMG_001_RAF.avif"),
            ]
        );
    }

    #[test]
    fn skip_same_format_skips_matching_photos() {
        let jpg = entry("/shoot/a.jpg", "JPEG", false);
        let png = entry("/shoot/b.png", "PNG", false);
        let all = vec![jpg.clone(), png.clone()];
        let photo_cfg = PhotoConfig {
            format: PhotoFormat::Jpeg,
            ..PhotoConfig::default()
        };
        let out = OutputConfig {
            skip_same_format: true,
            mode: OutputMode::InPlaceTrash,
            ..OutputConfig::default()
        };
        let plan = build_plan(
            &[jpg.path.clone(), png.path.clone()],
            &all,
            &HashMap::new(),
            &HashMap::new(),
            true,
            Path::new("/shoot"),
            &photo_cfg,
            &VideoConfig::default(),
            &out,
            true,
            true,
        );
        assert_eq!(plan.photo_count, 1);
        assert_eq!(plan.skipped_preflight, 1);
        assert!(plan.items[0].skip_reason.is_some());
        assert!(plan.items[1].skip_reason.is_none());
    }
}
