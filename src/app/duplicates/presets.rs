use super::DuplicateGroup;
use crate::app::library::records as catalog;
use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DuplicateSelectPreset {
    CopyNamed,
    KeepShortestName,
    KeepOldestOrShallowest,
    KeepHighestRated,
}

impl DuplicateSelectPreset {
    pub fn from_index(index: i32) -> Option<Self> {
        match index {
            0 => Some(Self::CopyNamed),
            1 => Some(Self::KeepShortestName),
            2 => Some(Self::KeepOldestOrShallowest),
            3 => Some(Self::KeepHighestRated),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopySuffixMatch {
    pub base_stem: String,
    pub rank: u32,
    pub requires_base_match: bool,
}

/// Scan `paths` for exact byte-for-byte duplicate files using a 3-stage pipeline:
/// 1. Group by file size (skipping non-files and 0-byte files).
/// 2. Compute a partial SHA-256 hash (first, middle, and last 64 KiB) for size collisions.
/// 3. Stream a full SHA-256 hash only for partial-hash collisions.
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

    None
}

/// Parse a copy suffix on a file stem (without extension), returning `(base_stem, rank)`.
#[cfg(test)]
pub fn parse_copy_suffix(stem: &str) -> Option<(String, u32)> {
    match_copy_suffix(stem).map(|m| (m.base_stem, m.rank))
}

/// Returns true if `path` looks like a copy-named duplicate within `group_paths`.
///
/// High-confidence suffixes (`(1)`, `copy`, `- Copy (2)`) always return true; dash/underscore
/// numeric suffixes (`-1`, `_1`, ` - 1`) only return true if another path in the same group has
/// the matching base stem (case-insensitive) or a strictly lower copy suffix rank for that base.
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

/// Select duplicate paths to remove according to `preset`.
///
/// Hard invariant: never selects all files in any group — at least 1 file in every group
/// always remains unselected.
pub fn select_by_preset(
    groups: &[DuplicateGroup],
    preset: DuplicateSelectPreset,
    edits: &HashMap<PathBuf, catalog::Edit>,
) -> HashSet<PathBuf> {
    let mut selected = HashSet::new();

    for group in groups {
        if group.paths.len() < 2 {
            continue;
        }

        match preset {
            DuplicateSelectPreset::CopyNamed => {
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
                    // Guardrail: every file matched copy-named, so keep the best 1 unselected.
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
                        let a_score = edits
                            .get(*a)
                            .map_or(0, |e| if e.rejected { -1 } else { e.rating });
                        let b_score = edits
                            .get(*b)
                            .map_or(0, |e| if e.rejected { -1 } else { e.rating });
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
