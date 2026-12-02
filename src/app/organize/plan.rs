use crate::app::library::catalog;
use crate::media::{ImageEntry, decoder::is_raw};
use chrono::{DateTime, Datelike, Local, Utc};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OrganizeAction {
    #[default]
    Move,
    Copy,
}

impl OrganizeAction {
    pub fn from_index(index: i32) -> Self {
        match index {
            1 => Self::Copy,
            _ => Self::Move,
        }
    }

    #[cfg(test)]
    pub fn index(self) -> i32 {
        match self {
            Self::Move => 0,
            Self::Copy => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OrganizeAxis {
    #[default]
    None,
    Date,
    Camera,
    MediaType,
    Format,
    Rating,
    Orientation,
    Resolution,
}

impl OrganizeAxis {
    pub fn from_index(index: i32) -> Self {
        match index {
            1 => Self::Date,
            2 => Self::Camera,
            3 => Self::MediaType,
            4 => Self::Format,
            5 => Self::Rating,
            6 => Self::Orientation,
            7 => Self::Resolution,
            _ => Self::None,
        }
    }

    #[cfg(test)]
    pub fn index(self) -> i32 {
        match self {
            Self::None => 0,
            Self::Date => 1,
            Self::Camera => 2,
            Self::MediaType => 3,
            Self::Format => 4,
            Self::Rating => 5,
            Self::Orientation => 6,
            Self::Resolution => 7,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DateFormat {
    Year,
    #[default]
    YearMonth,
    YearMonthName,
    YearMonthFlat,
    Date,
    YearMonthDay,
}

impl DateFormat {
    pub fn from_index(index: i32) -> Self {
        match index {
            0 => Self::Year,
            1 => Self::YearMonth,
            2 => Self::YearMonthName,
            3 => Self::YearMonthFlat,
            4 => Self::Date,
            5 => Self::YearMonthDay,
            _ => Self::YearMonth,
        }
    }

    #[cfg(test)]
    pub fn index(self) -> i32 {
        match self {
            Self::Year => 0,
            Self::YearMonth => 1,
            Self::YearMonthName => 2,
            Self::YearMonthFlat => 3,
            Self::Date => 4,
            Self::YearMonthDay => 5,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CollisionPolicy {
    #[default]
    Rename,
    Skip,
    Ask,
}

impl CollisionPolicy {
    pub fn from_index(index: i32) -> Self {
        match index {
            1 => Self::Skip,
            2 => Self::Ask,
            _ => Self::Rename,
        }
    }

    #[cfg(test)]
    pub fn index(self) -> i32 {
        match self {
            Self::Rename => 0,
            Self::Skip => 1,
            Self::Ask => 2,
        }
    }
}

#[derive(Clone, Debug)]
pub struct OrganizeConfig {
    pub action: OrganizeAction,
    pub destination: PathBuf,
    pub primary: OrganizeAxis,
    pub secondary: OrganizeAxis,
    pub date_format: DateFormat,
    pub include_pairs: bool,
    pub collision: CollisionPolicy,
    pub remove_empty_dirs: bool,
    pub source_root: PathBuf,
}

impl Default for OrganizeConfig {
    fn default() -> Self {
        Self {
            action: OrganizeAction::Move,
            destination: PathBuf::new(),
            primary: OrganizeAxis::Date,
            secondary: OrganizeAxis::None,
            date_format: DateFormat::YearMonth,
            include_pairs: true,
            collision: CollisionPolicy::Rename,
            remove_empty_dirs: false,
            source_root: PathBuf::new(),
        }
    }
}

/// Sanitizes a single path segment for cross-platform folder names.
pub fn sanitize_segment(raw: &str, fallback: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    let mut prev_space = false;

    for ch in raw.chars() {
        let illegal =
            matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || ch.is_control();
        if illegal || ch.is_whitespace() {
            if !prev_space {
                cleaned.push(' ');
                prev_space = true;
            }
        } else {
            cleaned.push(ch);
            prev_space = false;
        }
    }

    let trimmed = cleaned.trim_matches(|c: char| c.is_whitespace() || c == '.');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn date_subfolder(date: Option<DateTime<Utc>>, format: DateFormat) -> PathBuf {
    let Some(utc) = date else {
        return PathBuf::from("Unknown date");
    };
    let local = utc.with_timezone(&Local);
    let year = format!("{:04}", local.year());
    let month = format!("{:02}", local.month());
    let day = format!("{:02}", local.day());
    match format {
        DateFormat::Year => PathBuf::from(year),
        DateFormat::YearMonth => PathBuf::from(year).join(month),
        DateFormat::YearMonthName => {
            let month_name = local.format("%B");
            PathBuf::from(year).join(format!("{month} - {month_name}"))
        }
        DateFormat::YearMonthFlat => PathBuf::from(format!("{year}-{month}")),
        DateFormat::Date => PathBuf::from(format!("{year}-{month}-{day}")),
        DateFormat::YearMonthDay => PathBuf::from(year).join(month).join(day),
    }
}

fn axis_subfolder(
    axis: OrganizeAxis,
    entry: &ImageEntry,
    edit: &catalog::Edit,
    date_format: DateFormat,
) -> PathBuf {
    match axis {
        OrganizeAxis::None => PathBuf::new(),
        OrganizeAxis::Date => date_subfolder(entry.date, date_format),
        OrganizeAxis::Camera => PathBuf::from(sanitize_segment(
            &catalog::camera_label(entry),
            "Unknown camera",
        )),
        OrganizeAxis::MediaType => {
            if entry.video {
                PathBuf::from("Videos")
            } else if is_raw(&entry.format) {
                PathBuf::from("RAW")
            } else {
                PathBuf::from("Photos")
            }
        }
        OrganizeAxis::Format => {
            let upper = entry.format.trim().to_uppercase();
            PathBuf::from(sanitize_segment(&upper, "Other"))
        }
        OrganizeAxis::Rating => {
            if edit.rejected {
                PathBuf::from("Rejected")
            } else if edit.rating == 1 {
                PathBuf::from("1 Star")
            } else if edit.rating > 1 {
                PathBuf::from(format!("{} Stars", edit.rating))
            } else {
                PathBuf::from("Unrated")
            }
        }
        OrganizeAxis::Orientation => match catalog::dimensions(entry) {
            Some((w, h)) if w > h => PathBuf::from("Landscape"),
            Some((w, h)) if h > w => PathBuf::from("Portrait"),
            Some(_) => PathBuf::from("Square"),
            None => PathBuf::from("Unknown orientation"),
        },
        OrganizeAxis::Resolution => match catalog::dimensions(entry) {
            Some((w, h)) => PathBuf::from(format!("{w}x{h}")),
            None => PathBuf::from("Unknown resolution"),
        },
    }
}

/// Computes the relative destination subfolder for a single media entry under `config`.
pub fn relative_subfolder(
    entry: &ImageEntry,
    edit: &catalog::Edit,
    config: &OrganizeConfig,
) -> PathBuf {
    let mut rel = PathBuf::new();
    if config.primary != OrganizeAxis::None {
        rel.push(axis_subfolder(
            config.primary,
            entry,
            edit,
            config.date_format,
        ));
    }
    if config.secondary != OrganizeAxis::None && config.secondary != config.primary {
        rel.push(axis_subfolder(
            config.secondary,
            entry,
            edit,
            config.date_format,
        ));
    }
    rel
}

#[derive(Clone)]
pub struct PlannedItem {
    pub entry: ImageEntry,
    pub edit: catalog::Edit,
    pub relative_dir: PathBuf,
    pub pair_group: Option<usize>,
}

/// Expands selected items (and optional RAW+JPEG paired companions) into an ordered plan.
/// Paired companions inherit the primary item's relative subfolder and share a `pair_group`
/// so conflict resolution keeps RAW+JPEG pairs together.
pub fn plan_items(
    items: &[(&ImageEntry, catalog::Edit)],
    pairs: &HashMap<PathBuf, PathBuf>,
    all_entries: &[ImageEntry],
    edits: &HashMap<PathBuf, catalog::Edit>,
    config: &OrganizeConfig,
) -> Vec<PlannedItem> {
    let entry_map: HashMap<&Path, &ImageEntry> = all_entries
        .iter()
        .map(|entry| (entry.path.as_path(), entry))
        .collect();
    let mut seen: HashSet<PathBuf> = HashSet::with_capacity(items.len());
    let mut plan = Vec::with_capacity(items.len());
    let mut next_pair_group = 0usize;

    for (entry, edit) in items {
        if !seen.insert(entry.path.clone()) {
            continue;
        }
        let rel = relative_subfolder(entry, edit, config);
        let companion = if config.include_pairs
            && let Some(companion_path) = pairs.get(&entry.path)
            && !seen.contains(companion_path)
            && let Some(companion_entry) = entry_map.get(companion_path.as_path())
        {
            Some((companion_path.clone(), (*companion_entry).clone()))
        } else {
            None
        };
        let group_id = if companion.is_some() {
            let id = next_pair_group;
            next_pair_group += 1;
            Some(id)
        } else {
            None
        };

        plan.push(PlannedItem {
            entry: (*entry).clone(),
            edit: edit.clone(),
            relative_dir: rel.clone(),
            pair_group: group_id,
        });

        if let Some((companion_path, companion_entry)) = companion {
            seen.insert(companion_path.clone());
            let companion_edit = edits.get(&companion_path).cloned().unwrap_or_default();
            plan.push(PlannedItem {
                entry: companion_entry,
                edit: companion_edit,
                relative_dir: rel,
                pair_group: group_id,
            });
        }
    }

    plan
}

#[derive(Clone, Debug, Default)]
pub struct OrganizePreview {
    pub file_count: usize,
    pub total_bytes: u64,
    pub subfolder_count: usize,
    pub unchanged_count: usize,
    pub examples: Vec<String>,
}

pub fn preview_from_plan(plan: &[PlannedItem], destination: &Path) -> OrganizePreview {
    let mut preview = OrganizePreview::default();
    let mut subfolders: HashSet<PathBuf> = HashSet::new();

    for item in plan {
        preview.file_count += 1;
        let bytes = fs::metadata(&item.entry.path)
            .map(|m| m.len())
            .ok()
            .or_else(|| catalog::file_size(&item.entry))
            .unwrap_or(0);
        preview.total_bytes = preview.total_bytes.saturating_add(bytes);

        if !item.relative_dir.as_os_str().is_empty() {
            subfolders.insert(item.relative_dir.clone());
        }

        let target_dir = if item.relative_dir.as_os_str().is_empty() {
            destination.to_path_buf()
        } else {
            destination.join(&item.relative_dir)
        };
        let file_name = item
            .entry
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let target_path = target_dir.join(&file_name);
        if item.entry.path == target_path {
            preview.unchanged_count += 1;
        }

        if preview.examples.len() < 3 && !file_name.is_empty() {
            let rel_display = if item.relative_dir.as_os_str().is_empty() {
                file_name.clone()
            } else {
                let rel_str = item
                    .relative_dir
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                format!("{rel_str}/{file_name}")
            };
            preview
                .examples
                .push(format!("{file_name} \u{2192} {rel_display}"));
        }
    }

    preview.subfolder_count = subfolders.len();
    preview
}

#[cfg(test)]
pub fn build_preview(
    items: &[(&ImageEntry, catalog::Edit)],
    pairs: &HashMap<PathBuf, PathBuf>,
    all_entries: &[ImageEntry],
    edits: &HashMap<PathBuf, catalog::Edit>,
    config: &OrganizeConfig,
) -> OrganizePreview {
    let plan = plan_items(items, pairs, all_entries, edits, config);
    preview_from_plan(&plan, &config.destination)
}

pub fn format_preview_summary(preview: &OrganizePreview) -> String {
    let files_word = if preview.file_count == 1 {
        "file"
    } else {
        "files"
    };
    let size_part = if preview.total_bytes > 0 {
        format!(" ({})", catalog::format_size_short(preview.total_bytes))
    } else {
        String::new()
    };
    let dest_part = if preview.subfolder_count == 0 {
        "destination folder".to_string()
    } else if preview.subfolder_count == 1 {
        "1 subfolder".to_string()
    } else {
        format!("{} subfolders", preview.subfolder_count)
    };
    let unchanged_part = if preview.unchanged_count > 0 {
        format!(" \u{00b7} {} already in place", preview.unchanged_count)
    } else {
        String::new()
    };
    format!(
        "{} {files_word}{size_part} \u{2192} {dest_part}{unchanged_part}",
        preview.file_count
    )
}
