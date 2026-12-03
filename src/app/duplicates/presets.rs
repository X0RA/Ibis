use super::{DuplicateGroup, DuplicateModeKind, phash};
use crate::{
    app::library::records as catalog,
    media::{ImageEntry, decoder::is_raw},
};
use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DuplicateSelectPreset {
    /// Exact mode 1-click default: keep 1 per group, protecting rated files and preferring
    /// to select `-1` / `(1)` / `copy` duplicates first with deterministic fallback.
    SmartExact,
    /// Similar mode 1-click default: keep highest quality (resolution, RAW/lossless, EXIF, size, rating).
    KeepHighestQuality,
    /// Only select copy-named files (`-1`, `(1)`, `copy`), leaving groups without copy names untouched.
    CopyNamedOnly,
    KeepLargestFile,
    KeepShortestName,
    KeepOldestOrShallowest,
    KeepHighestRated,
}

impl DuplicateSelectPreset {
    /// Mode-aware dropdown index mapping matching `DuplicatesBar`'s `PresetMenu`.
    pub fn from_menu_index(mode: DuplicateModeKind, index: i32) -> Option<Self> {
        match mode {
            DuplicateModeKind::Exact => match index {
                0 => Some(Self::SmartExact),
                1 => Some(Self::CopyNamedOnly),
                2 => Some(Self::KeepShortestName),
                3 => Some(Self::KeepOldestOrShallowest),
                4 => Some(Self::KeepHighestRated),
                5 => Some(Self::KeepLargestFile),
                _ => None,
            },
            DuplicateModeKind::Similar => match index {
                0 => Some(Self::KeepHighestQuality),
                1 => Some(Self::KeepLargestFile),
                2 => Some(Self::KeepHighestRated),
                3 => Some(Self::KeepShortestName),
                4 => Some(Self::KeepOldestOrShallowest),
                5 => Some(Self::CopyNamedOnly),
                _ => None,
            },
        }
    }

    pub fn primary_for(mode: DuplicateModeKind) -> Self {
        match mode {
            DuplicateModeKind::Exact => Self::SmartExact,
            DuplicateModeKind::Similar => Self::KeepHighestQuality,
        }
    }
}

/// Read-only catalog context used by quality and pair-aware presets.
pub struct PresetContext<'a> {
    pub edits: &'a HashMap<PathBuf, catalog::Edit>,
    pub entries: &'a HashMap<PathBuf, &'a ImageEntry>,
    pub pairs: &'a HashMap<PathBuf, PathBuf>,
}

impl<'a> PresetContext<'a> {
    pub fn empty(
        edits: &'a HashMap<PathBuf, catalog::Edit>,
        entries: &'a HashMap<PathBuf, &'a ImageEntry>,
        pairs: &'a HashMap<PathBuf, PathBuf>,
    ) -> Self {
        Self {
            edits,
            entries,
            pairs,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopySuffixMatch {
    pub base_stem: String,
    pub rank: u32,
    pub requires_base_match: bool,
}

pub(super) fn filename_len(path: &Path) -> usize {
    path.file_name()
        .map(|name| name.to_string_lossy().chars().count())
        .unwrap_or(usize::MAX)
}

pub(super) fn path_depth(path: &Path) -> usize {
    path.components().count()
}

fn file_stem_str(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_string_lossy();
    if stem.is_empty() {
        None
    } else {
        Some(stem.into_owned())
    }
}

fn strip_ascii_ci_suffix<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let len = suffix.len();
    if s.len() < len {
        return None;
    }
    let split = s.len() - len;
    if !s.is_char_boundary(split) {
        return None;
    }
    if s[split..].eq_ignore_ascii_case(suffix) {
        Some(&s[..split])
    } else {
        None
    }
}

fn split_trailing_ascii_digits(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    let mut idx = bytes.len();
    while idx > 0 && bytes[idx - 1].is_ascii_digit() {
        idx -= 1;
    }
    if idx == bytes.len() {
        return None;
    }
    Some((&s[..idx], &s[idx..]))
}

/// Strip a word-separated `"copy"` suffix (case-insensitive) from `s`, returning the base stem.
fn strip_word_copy_suffix(s: &str) -> Option<&str> {
    let before_copy = strip_ascii_ci_suffix(s, "copy")?;
    if before_copy.is_empty() {
        return None;
    }
    let last = before_copy.as_bytes()[before_copy.len() - 1];
    if !matches!(last, b' ' | b'-' | b'_') {
        return None;
    }
    let trimmed = before_copy.trim_end_matches(' ');
    let stripped = trimmed
        .strip_suffix('-')
        .or_else(|| trimmed.strip_suffix('_'))
        .unwrap_or(trimmed);
    let base = stripped.trim_end_matches(' ');
    if base.is_empty() {
        return None;
    }
    Some(base)
}

/// Classify a file stem for common duplicate/copy suffixes, distinguishing high-confidence
/// patterns (`(1)`, `copy`, `- Copy (2)`) from dash/underscore numeric suffixes (`-1`, `_1`)
/// that require base-stem verification against another file in the same duplicate group.
pub fn match_copy_suffix(stem: &str) -> Option<CopySuffixMatch> {
    let s = stem.trim_end();
    if s.is_empty() {
        return None;
    }

    // 1. Parenthesized suffixes: "(copy)", "(copy 2)", "- Copy (2)", "(1)", "(2)"
    if let Some(without_close) = s.strip_suffix(')')
        && let Some(open_idx) = without_close.rfind('(')
    {
        let inside = without_close[open_idx + 1..].trim();
        let before_paren = without_close[..open_idx].trim_end();

        // 1a. "photo (copy)" or "photo (copy 2)"
        if !before_paren.is_empty() {
            if inside.eq_ignore_ascii_case("copy") {
                return Some(CopySuffixMatch {
                    base_stem: before_paren.to_string(),
                    rank: 1,
                    requires_base_match: false,
                });
            }
            if let Some((before_num, digits)) = split_trailing_ascii_digits(inside)
                && let Ok(rank) = digits.parse::<u32>()
                && rank >= 1
            {
                let before_num = before_num.trim_end_matches([' ', '-', '_']);
                if before_num.eq_ignore_ascii_case("copy") {
                    return Some(CopySuffixMatch {
                        base_stem: before_paren.to_string(),
                        rank,
                        requires_base_match: false,
                    });
                }
            }
        }

        // 1b. "IMG_1234 - Copy (2)" or "IMG_1234 (1)" / "IMG_1234(2)"
        if !inside.is_empty()
            && inside.bytes().all(|b| b.is_ascii_digit())
            && !inside.starts_with('0')
            && let Ok(rank) = inside.parse::<u32>()
            && (1..=999).contains(&rank)
        {
            if let Some(base) = strip_word_copy_suffix(before_paren) {
                return Some(CopySuffixMatch {
                    base_stem: base.to_string(),
                    rank,
                    requires_base_match: false,
                });
            }
            if !before_paren.is_empty() {
                return Some(CopySuffixMatch {
                    base_stem: before_paren.to_string(),
                    rank,
                    requires_base_match: true,
                });
            }
        }
    }

    // 2. Word copy suffix without trailing number:
    //    "IMG_1234 copy", "IMG_1234 - Copy", "IMG_1234_copy", "IMG_1234-copy"
    if let Some(base) = strip_word_copy_suffix(s) {
        return Some(CopySuffixMatch {
            base_stem: base.to_string(),
            rank: 1,
            requires_base_match: false,
        });
    }

    // 3 & 4. Trailing numeric suffixes
    if let Some((before_digits, digits)) = split_trailing_ascii_digits(s)
        && let Ok(rank) = digits.parse::<u32>()
        && rank >= 1
    {
        // 3. Word copy suffix with trailing number:
        //    "IMG_1234 copy 2", "IMG_1234 - Copy 2", "IMG_1234_copy_2", "IMG_1234-copy-2"
        if !before_digits.is_empty()
            && matches!(
                before_digits.as_bytes()[before_digits.len() - 1],
                b' ' | b'-' | b'_'
            )
        {
            let before_sep = before_digits.trim_end_matches([' ', '-', '_']);
            if let Some(base) = strip_word_copy_suffix(before_sep) {
                return Some(CopySuffixMatch {
                    base_stem: base.to_string(),
                    rank,
                    requires_base_match: false,
                });
            }
        }

        // 4. Dash/underscore numeric suffix (requires base-stem verification in group):
        //    "IMG_1234-1", "IMG_1234_1", "IMG_1234 - 1"
        //    Exclude leading-zero or 3+ digit counters (e.g. camera sequence numbers like
        //    "IMG_1234" vs "IMG_1235" or "DSC_0001" vs "DSC_0002") so burst frames aren't
        //    misclassified as copy-named duplicates.
        if !digits.starts_with('0') && rank <= 99 {
            let trimmed = before_digits.trim_end_matches(' ');
            if let Some(stripped) = trimmed
                .strip_suffix('-')
                .or_else(|| trimmed.strip_suffix('_'))
            {
                let base = stripped.trim_end_matches(' ');
                if !base.is_empty() {
                    return Some(CopySuffixMatch {
                        base_stem: base.to_string(),
                        rank,
                        requires_base_match: true,
                    });
                }
            }
        }
    }

    None
}

/// Parse a copy suffix on a file stem (without extension), returning `(base_stem, rank)`.
#[cfg(test)]
pub fn parse_copy_suffix(stem: &str) -> Option<(String, u32)> {
    match_copy_suffix(stem).map(|m| (m.base_stem, m.rank))
}

/// Returns true if `path` looks like a copy-named duplicate within `group_paths`.
pub fn is_copy_named_in_group(path: &Path, group_paths: &[PathBuf]) -> bool {
    let Some(stem) = file_stem_str(path) else {
        return false;
    };
    let Some(matched) = match_copy_suffix(&stem) else {
        return false;
    };
    if !matched.requires_base_match {
        return true;
    }
    let target_base = matched.base_stem.to_lowercase();
    group_paths.iter().any(|other| {
        if other.as_path() == path {
            return false;
        }
        let Some(other_stem) = file_stem_str(other) else {
            return false;
        };
        if other_stem.to_lowercase() == target_base {
            return true;
        }
        if let Some(other_match) = match_copy_suffix(&other_stem)
            && other_match.base_stem.to_lowercase() == target_base
            && other_match.rank < matched.rank
        {
            return true;
        }
        false
    })
}

fn format_quality_tier(entry: Option<&ImageEntry>) -> u8 {
    let Some(e) = entry else {
        return 2;
    };
    if is_raw(&e.format) {
        return 0;
    }
    match e.format.as_str() {
        "TIFF" | "TIF" | "PNG" | "BMP" | "EXR" | "HDR" | "PNM" | "PPM" | "PGM" => 1,
        _ => 2,
    }
}

fn exif_richness_tier(entry: Option<&ImageEntry>) -> u8 {
    let Some(e) = entry else {
        return 2;
    };
    let has_camera = e
        .metadata
        .get("Model")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty())
        || e.metadata
            .get("Make")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty());
    let has_capture_date = e.date.is_some()
        && matches!(
            e.source,
            "EXIF capture date" | "EXIF digitized date" | "EXIF date"
        );
    match (has_camera, has_capture_date) {
        (true, true) => 0,
        (true, false) | (false, true) => 1,
        (false, false) => 2,
    }
}

fn pixel_count(entry: Option<&ImageEntry>) -> u64 {
    let Some(e) = entry else {
        return 0;
    };
    phash::display_dimensions_with_video_rotation(e)
        .map_or(0, |(w, h)| u64::from(w).saturating_mul(u64::from(h)))
}

fn video_duration_ms(entry: Option<&ImageEntry>) -> u64 {
    let Some(e) = entry else {
        return 0;
    };
    e.metadata
        .get("Duration")
        .and_then(|v| v.as_f64())
        .filter(|d| d.is_finite() && *d > 0.0)
        .map_or(0, |d| (d * 1000.0).round() as u64)
}

fn rating_info(edits: &HashMap<PathBuf, catalog::Edit>, path: &Path) -> (bool, i32) {
    edits.get(path).map_or((false, 0), |e| {
        (e.rejected, if e.rejected { -1 } else { e.rating })
    })
}

/// Deterministic, transitive "best quality" keeper picker used by both `KeepHighestQuality`
/// and the `"Best"` badge in Similar mode.
pub fn recommended_quality_keeper<'a>(
    group: &'a DuplicateGroup,
    ctx: &PresetContext<'_>,
) -> Option<&'a PathBuf> {
    if group.paths.is_empty() {
        return None;
    }

    // Step 1: Restrict to non-rejected items whenever at least one non-rejected copy exists.
    let non_rejected: Vec<&PathBuf> = group
        .paths
        .iter()
        .filter(|p| !rating_info(ctx.edits, p).0)
        .collect();
    let pool: Vec<&PathBuf> = if non_rejected.is_empty() {
        group.paths.iter().collect()
    } else {
        non_rejected
    };

    // Step 2: Transitive resolution shortlist — keep candidates within 2% of the group's max pixels.
    let max_px = pool
        .iter()
        .map(|p| pixel_count(ctx.entries.get(*p).copied()))
        .max()
        .unwrap_or(0);
    let shortlisted: Vec<&PathBuf> = if max_px > 0 {
        pool.into_iter()
            .filter(|p| {
                let px = pixel_count(ctx.entries.get(*p).copied());
                u128::from(px).saturating_mul(100) >= u128::from(max_px).saturating_mul(98)
            })
            .collect()
    } else {
        pool
    };

    let is_video_group = shortlisted
        .iter()
        .any(|p| ctx.entries.get(*p).is_some_and(|e| e.video));

    shortlisted.into_iter().min_by(|a, b| {
        let ea = ctx.entries.get(*a).copied();
        let eb = ctx.entries.get(*b).copied();
        let size_a = group.file_size(a);
        let size_b = group.file_size(b);
        let (_, rate_a) = rating_info(ctx.edits, a);
        let (_, rate_b) = rating_info(ctx.edits, b);
        let copy_a = is_copy_named_in_group(a, &group.paths);
        let copy_b = is_copy_named_in_group(b, &group.paths);

        if is_video_group {
            Reverse(size_a)
                .cmp(&Reverse(size_b))
                .then_with(|| Reverse(video_duration_ms(ea)).cmp(&Reverse(video_duration_ms(eb))))
                .then_with(|| Reverse(rate_a).cmp(&Reverse(rate_b)))
                .then_with(|| copy_a.cmp(&copy_b))
                .then_with(|| path_depth(a).cmp(&path_depth(b)))
                .then_with(|| filename_len(a).cmp(&filename_len(b)))
                .then_with(|| a.cmp(b))
        } else {
            format_quality_tier(ea)
                .cmp(&format_quality_tier(eb))
                .then_with(|| exif_richness_tier(ea).cmp(&exif_richness_tier(eb)))
                .then_with(|| Reverse(size_a).cmp(&Reverse(size_b)))
                .then_with(|| Reverse(rate_a).cmp(&Reverse(rate_b)))
                .then_with(|| copy_a.cmp(&copy_b))
                .then_with(|| path_depth(a).cmp(&path_depth(b)))
                .then_with(|| filename_len(a).cmp(&filename_len(b)))
                .then_with(|| a.cmp(b))
        }
    })
}

/// Deterministic `SmartExact` keeper picker: protects rated/non-rejected files first, then
/// prefers keeping non-copy-named originals, then prefers keeping files in directories that
/// already hold an earlier chosen paired partner, then shallowest / shortest / oldest / path.
pub fn recommended_exact_keeper<'a>(
    group: &'a DuplicateGroup,
    ctx: &PresetContext<'_>,
    kept_partner_dirs: &HashSet<&Path>,
) -> Option<&'a PathBuf> {
    group.paths.iter().min_by(|a, b| {
        let (rej_a, rate_a) = rating_info(ctx.edits, a);
        let (rej_b, rate_b) = rating_info(ctx.edits, b);
        let copy_a = is_copy_named_in_group(a, &group.paths);
        let copy_b = is_copy_named_in_group(b, &group.paths);
        let pair_kept_a = ctx
            .pairs
            .get(*a)
            .and_then(|partner| partner.parent())
            .is_some_and(|dir| kept_partner_dirs.contains(dir));
        let pair_kept_b = ctx
            .pairs
            .get(*b)
            .and_then(|partner| partner.parent())
            .is_some_and(|dir| kept_partner_dirs.contains(dir));
        let mtime_a = fs::metadata(a).and_then(|m| m.modified()).ok();
        let mtime_b = fs::metadata(b).and_then(|m| m.modified()).ok();

        rej_a
            .cmp(&rej_b)
            .then_with(|| Reverse(rate_a).cmp(&Reverse(rate_b)))
            .then_with(|| copy_a.cmp(&copy_b))
            .then_with(|| Reverse(pair_kept_a).cmp(&Reverse(pair_kept_b)))
            .then_with(|| path_depth(a).cmp(&path_depth(b)))
            .then_with(|| filename_len(a).cmp(&filename_len(b)))
            .then_with(|| mtime_a.is_none().cmp(&mtime_b.is_none()))
            .then_with(|| mtime_a.cmp(&mtime_b))
            .then_with(|| a.cmp(b))
    })
}

/// Recommended keeper for a group in the active mode (used for the `"Best"` badge and
/// split-group safety fallback).
pub fn recommended_keeper<'a>(
    mode: DuplicateModeKind,
    group: &'a DuplicateGroup,
    ctx: &PresetContext<'_>,
) -> Option<&'a PathBuf> {
    match mode {
        DuplicateModeKind::Exact => recommended_exact_keeper(group, ctx, &HashSet::new()),
        DuplicateModeKind::Similar => recommended_quality_keeper(group, ctx),
    }
}

/// Select duplicate paths to remove according to `preset`.
///
/// Hard invariant: never selects all files in any group — at least 1 file in every group
/// always remains unselected.
pub fn select_by_preset(
    groups: &[DuplicateGroup],
    preset: DuplicateSelectPreset,
    ctx: &PresetContext<'_>,
) -> HashSet<PathBuf> {
    let mut selected = HashSet::new();
    let mut kept_partner_dirs: HashSet<&Path> = HashSet::new();

    for group in groups {
        if group.paths.len() < 2 {
            continue;
        }

        match preset {
            DuplicateSelectPreset::SmartExact => {
                if let Some(keeper) = recommended_exact_keeper(group, ctx, &kept_partner_dirs) {
                    if let Some(dir) = keeper.parent() {
                        kept_partner_dirs.insert(dir);
                    }
                    for path in &group.paths {
                        if path != keeper {
                            selected.insert(path.clone());
                        }
                    }
                }
            }

            DuplicateSelectPreset::KeepHighestQuality => {
                if let Some(keeper) = recommended_quality_keeper(group, ctx) {
                    for path in &group.paths {
                        if path != keeper {
                            selected.insert(path.clone());
                        }
                    }
                }
            }

            DuplicateSelectPreset::CopyNamedOnly => {
                let copy_named: Vec<&PathBuf> = group
                    .paths
                    .iter()
                    .filter(|p| is_copy_named_in_group(p, &group.paths))
                    .collect();

                if copy_named.is_empty() {
                    continue;
                }

                if copy_named.len() < group.paths.len() {
                    for path in copy_named {
                        selected.insert(path.clone());
                    }
                } else {
                    let keeper = group
                        .paths
                        .iter()
                        .min_by(|a, b| {
                            filename_len(a)
                                .cmp(&filename_len(b))
                                .then_with(|| path_depth(a).cmp(&path_depth(b)))
                                .then_with(|| a.cmp(b))
                        })
                        .expect("group has at least 2 paths");

                    for path in &group.paths {
                        if path != keeper {
                            selected.insert(path.clone());
                        }
                    }
                }
            }

            DuplicateSelectPreset::KeepLargestFile => {
                let keeper = group
                    .paths
                    .iter()
                    .min_by(|a, b| {
                        Reverse(group.file_size(a))
                            .cmp(&Reverse(group.file_size(b)))
                            .then_with(|| {
                                is_copy_named_in_group(a, &group.paths)
                                    .cmp(&is_copy_named_in_group(b, &group.paths))
                            })
                            .then_with(|| path_depth(a).cmp(&path_depth(b)))
                            .then_with(|| filename_len(a).cmp(&filename_len(b)))
                            .then_with(|| a.cmp(b))
                    })
                    .expect("group has at least 2 paths");

                for path in &group.paths {
                    if path != keeper {
                        selected.insert(path.clone());
                    }
                }
            }

            DuplicateSelectPreset::KeepShortestName => {
                let keeper = group
                    .paths
                    .iter()
                    .min_by(|a, b| {
                        filename_len(a)
                            .cmp(&filename_len(b))
                            .then_with(|| {
                                is_copy_named_in_group(a, &group.paths)
                                    .cmp(&is_copy_named_in_group(b, &group.paths))
                            })
                            .then_with(|| path_depth(a).cmp(&path_depth(b)))
                            .then_with(|| a.cmp(b))
                    })
                    .expect("group has at least 2 paths");

                for path in &group.paths {
                    if path != keeper {
                        selected.insert(path.clone());
                    }
                }
            }

            DuplicateSelectPreset::KeepOldestOrShallowest => {
                let keeper = group
                    .paths
                    .iter()
                    .min_by_key(|p| {
                        let mtime = fs::metadata(p).and_then(|m| m.modified()).ok();
                        (
                            path_depth(p),
                            mtime.is_none(),
                            mtime,
                            filename_len(p),
                            (*p).clone(),
                        )
                    })
                    .expect("group has at least 2 paths");

                for path in &group.paths {
                    if path != keeper {
                        selected.insert(path.clone());
                    }
                }
            }

            DuplicateSelectPreset::KeepHighestRated => {
                let keeper = group
                    .paths
                    .iter()
                    .min_by(|a, b| {
                        let (_, a_score) = rating_info(ctx.edits, a);
                        let (_, b_score) = rating_info(ctx.edits, b);
                        Reverse(a_score)
                            .cmp(&Reverse(b_score))
                            .then_with(|| {
                                is_copy_named_in_group(a, &group.paths)
                                    .cmp(&is_copy_named_in_group(b, &group.paths))
                            })
                            .then_with(|| filename_len(a).cmp(&filename_len(b)))
                            .then_with(|| path_depth(a).cmp(&path_depth(b)))
                            .then_with(|| a.cmp(b))
                    })
                    .expect("group has at least 2 paths");

                for path in &group.paths {
                    if path != keeper {
                        selected.insert(path.clone());
                    }
                }
            }
        }
    }

    selected
}
