use super::{
    catalog::{self, Edit},
    sorting,
};
use crate::app::{
    AppWindow, DateMark, DetailRow, ImageRow, LibraryBand, PAGE_LIBRARY, State, duplicates,
};
use crate::media::{self, ImageEntry};
use chrono::Datelike;
use slint::{ComponentHandle, Model, VecModel};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
};

/// UI-thread true LRU of decoded `slint::Image` thumbnail handles.
/// Avoids Slint's 5 MiB thread-local `load_from_path` cache cliff and eliminates
/// all UI-thread disk I/O and PNG/JPEG decoding during grid rebuilds and scrolls.
#[derive(Default)]
struct ThumbImageCache {
    map: HashMap<PathBuf, (slint::Image, u64)>,
    clock: u64,
}

thread_local! {
    static THUMB_IMAGES: RefCell<ThumbImageCache> = RefCell::new(ThumbImageCache::default());
}

pub(crate) fn thumb_cache_insert(path: &Path, image: slint::Image) {
    THUMB_IMAGES.with(|cell| {
        let mut cache = cell.borrow_mut();
        cache.clock = cache.clock.wrapping_add(1);
        let tick = cache.clock;
        cache.map.insert(path.to_path_buf(), (image, tick));
    });
}

pub(crate) fn thumb_cache_get(path: &Path) -> Option<slint::Image> {
    THUMB_IMAGES.with(|cell| {
        let mut cache = cell.borrow_mut();
        let tick = cache.clock.wrapping_add(1);
        if let Some((img, last_used)) = cache.map.get_mut(path) {
            *last_used = tick;
            let cloned = img.clone();
            cache.clock = tick;
            Some(cloned)
        } else {
            None
        }
    })
}

pub(crate) fn thumb_cache_contains(path: &Path) -> bool {
    THUMB_IMAGES.with(|cell| cell.borrow().map.contains_key(path))
}

pub(crate) fn thumb_cache_len() -> usize {
    THUMB_IMAGES.with(|cell| cell.borrow().map.len())
}

pub(crate) fn thumb_cache_remove(path: &Path) {
    THUMB_IMAGES.with(|cell| {
        cell.borrow_mut().map.remove(path);
    });
}

pub(crate) fn thumb_cache_rename_batch(moves: &[(PathBuf, PathBuf)]) {
    if moves.is_empty() {
        return;
    }
    THUMB_IMAGES.with(|cell| {
        let mut cache = cell.borrow_mut();
        let extracted: Vec<_> = moves
            .iter()
            .filter_map(|(src, dst)| cache.map.remove(src).map(|entry| (dst.clone(), entry)))
            .collect();
        for (dst, entry) in extracted {
            cache.map.insert(dst, entry);
        }
    });
}

pub(crate) fn thumb_cache_clear() {
    THUMB_IMAGES.with(|cell| {
        let mut cache = cell.borrow_mut();
        cache.map.clear();
    });
}

pub(crate) fn thumb_cache_retain(keep: &HashSet<PathBuf>) {
    THUMB_IMAGES.with(|cell| {
        cell.borrow_mut().map.retain(|p, _| keep.contains(p));
    });
}

pub(crate) fn thumb_cache_evict(wanted: &HashSet<PathBuf>, target: usize) -> Vec<PathBuf> {
    THUMB_IMAGES.with(|cell| {
        let mut cache = cell.borrow_mut();
        if cache.map.len() <= target {
            return Vec::new();
        }
        let need = cache.map.len() - target;
        let mut candidates: Vec<(u64, PathBuf)> = cache
            .map
            .iter()
            .filter(|(p, _)| !wanted.contains(*p))
            .map(|(p, (_, tick))| (*tick, p.clone()))
            .collect();
        candidates.sort_unstable_by_key(|(tick, _)| *tick);
        let mut removed = Vec::with_capacity(need.min(candidates.len()));
        for (_, path) in candidates.into_iter().take(need) {
            cache.map.remove(&path);
            removed.push(path);
        }
        removed
    })
}

pub fn project(w: &AppWindow, s: &mut State) {
    project_with_selection(w, s, None, None);
}

pub(crate) fn project_with_selection(
    w: &AppWindow,
    s: &mut State,
    preferred_path: Option<PathBuf>,
    fallback_index: Option<usize>,
) {
    s.library_dirty = false;
    let selected = preferred_path.or_else(|| {
        usize::try_from(w.get_library_selection())
            .ok()
            .and_then(|i| s.entries.get(i))
            .map(|e| e.path.clone())
    });
    if s.duplicate_mode {
        if let Some(ref report) = s.duplicate_report {
            let entry_map: std::collections::HashMap<&std::path::Path, &ImageEntry> =
                s.all.iter().map(|e| (e.path.as_path(), e)).collect();
            let mut entries = Vec::new();
            for group in &report.groups {
                for path in &group.paths {
                    if let Some(entry) = entry_map.get(path.as_path()) {
                        entries.push((*entry).clone());
                    }
                }
            }
            s.entries = entries;
        } else {
            s.entries.clear();
        }
        let visible_paths: Vec<PathBuf> = s.entries.iter().map(|e| e.path.clone()).collect();
        s.selection.prune_to_visible(&visible_paths);
    } else {
        let compiled = s.filter.compile();
        let default_edit = Edit::default();
        let filtered: Vec<&ImageEntry> = s
            .all
            .iter()
            .filter(|e| compiled.matches(e, s.edits.get(&e.path).unwrap_or(&default_edit)))
            .collect();
        let visible: HashSet<&Path> = filtered.iter().map(|e| e.path.as_path()).collect();
        s.entries = filtered
            .into_iter()
            .filter(|e| {
                !s.filter.pair
                    || !media::decoder::is_raw(&e.format)
                    || !s
                        .pairs
                        .get(&e.path)
                        .is_some_and(|p| visible.contains(p.as_path()))
            })
            .cloned()
            .collect();
        if w.get_group_mode() != 0 {
            s.sort_column = sorting::Column::Date;
            w.set_sort_column(sorting::Column::Date.index());
        }
        crate::app::state::sort_entries(s, s.sort_column, s.descending);
        let visible_paths: Vec<PathBuf> = s.entries.iter().map(|e| e.path.clone()).collect();
        s.selection.prune_to_visible(&visible_paths);
    }
    s.selected = selected.as_ref().and_then(|p| {
        s.entries.iter().position(|e| &e.path == p).or_else(|| {
            if s.duplicate_mode {
                None
            } else {
                s.pairs
                    .get(p)
                    .and_then(|q| s.entries.iter().position(|e| &e.path == q))
            }
        })
    });
    if s.selected.is_none() && !s.entries.is_empty() {
        s.selected = Some(
            fallback_index
                .map(|i| i.min(s.entries.len() - 1))
                .unwrap_or(0),
        );
    }
    w.set_library_selection(s.selected.map_or(-1, |i| i as i32));
    models(w, s);
}
pub fn models(w: &AppWindow, s: &mut State) {
    let columns = if w.get_grid() { s.columns.max(1) } else { 1 };
    s.positions = s
        .entries
        .iter()
        .enumerate()
        .map(|(i, e)| (e.path.clone(), i))
        .collect();
    let root_folder = PathBuf::from(w.get_folder().as_str());
    let dup_meta: std::collections::HashMap<PathBuf, (usize, String, i32, String, String)> = if s
        .duplicate_mode
    {
        s.duplicate_report
            .as_ref()
            .map(|report| {
                let entry_map: std::collections::HashMap<PathBuf, &ImageEntry> =
                    s.all.iter().map(|e| (e.path.clone(), e)).collect();
                let preset_ctx = duplicates::PresetContext::empty(&s.edits, &entry_map, &s.pairs);
                let mut map = std::collections::HashMap::new();
                for g in &report.groups {
                    let label = if report.mode == duplicates::DuplicateModeKind::Exact {
                        format!(
                            "Group {} · {} each ({} reclaimable)",
                            g.id,
                            duplicates::format_bytes(g.size),
                            duplicates::format_bytes(g.reclaimable_bytes())
                        )
                    } else if g.exact {
                        format!(
                            "Group {} · Identical · {} each ({} reclaimable)",
                            g.id,
                            duplicates::format_bytes(g.size),
                            duplicates::format_bytes(g.reclaimable_bytes())
                        )
                    } else {
                        let reclaim = g.reclaimable_bytes();
                        if reclaim > 0 {
                            format!(
                                "Group {} · {}% visual match · ~{} reclaimable",
                                g.id,
                                g.min_similarity_pct,
                                duplicates::format_bytes(reclaim)
                            )
                        } else {
                            format!("Group {} · {}% visual match", g.id, g.min_similarity_pct)
                        }
                    };

                    let count = g.paths.len() as i32;
                    let best_keeper = if report.mode == duplicates::DuplicateModeKind::Similar {
                        duplicates::recommended_quality_keeper(g, &preset_ctx).cloned()
                    } else {
                        None
                    };

                    let distinct_parents: std::collections::HashSet<Option<&std::path::Path>> =
                        g.paths.iter().map(|p| p.parent()).collect();
                    let spans_folders = distinct_parents.len() > 1;

                    for p in &g.paths {
                        let rel_parent = p
                            .parent()
                            .and_then(|dir| dir.strip_prefix(&root_folder).ok())
                            .map(|dir| dir.to_string_lossy().into_owned())
                            .unwrap_or_default();

                        let (subtitle, badge) =
                            if report.mode == duplicates::DuplicateModeKind::Exact {
                                let badge = if duplicates::is_copy_named_in_group(p, &g.paths) {
                                    "Copy".to_string()
                                } else {
                                    String::new()
                                };
                                (rel_parent, badge)
                            } else {
                                let dims_text = entry_map
                                    .get(p)
                                    .and_then(|e| {
                                        duplicates::phash::display_dimensions_with_video_rotation(e)
                                    })
                                    .map(|(w, h)| format!("{w}×{h}"))
                                    .unwrap_or_default();
                                let size_text = duplicates::format_bytes(g.file_size(p));
                                let metrics = if dims_text.is_empty() {
                                    size_text
                                } else {
                                    format!("{dims_text} · {size_text}")
                                };
                                let subtitle = if spans_folders && !rel_parent.is_empty() {
                                    let short_dir = p
                                        .parent()
                                        .and_then(|d| d.file_name())
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .filter(|n| !n.is_empty())
                                        .unwrap_or(rel_parent);
                                    format!("{short_dir} · {metrics}")
                                } else {
                                    metrics
                                };
                                let badge = if best_keeper.as_ref() == Some(p) {
                                    "Best".to_string()
                                } else if duplicates::is_copy_named_in_group(p, &g.paths) {
                                    "Copy".to_string()
                                } else {
                                    String::new()
                                };
                                (subtitle, badge)
                            };

                        map.insert(p.clone(), (g.id, label.clone(), count, subtitle, badge));
                    }
                }
                map
            })
            .unwrap_or_default()
    } else {
        std::collections::HashMap::new()
    };
    let group_mode = w.get_group_mode();
    let entry_group_keys: Vec<GroupKey> = if s.duplicate_mode {
        Vec::new()
    } else {
        s.entries.iter().map(|e| group_key(e, group_mode)).collect()
    };
    let mut counts = HashMap::<GroupKey, i32>::new();
    if !s.duplicate_mode {
        for &gk in &entry_group_keys {
            *counts.entry(gk).or_default() += 1;
        }
    }
    let mut rows = Vec::with_capacity(s.entries.len());
    let mut bands = Vec::new();
    s.bands.clear();
    let mut y = 0.;
    let mut prev_dup_id: Option<usize> = None;
    let mut prev_group_key: Option<GroupKey> = None;
    let mut i = 0;
    let is_grid = w.get_grid();
    let row_h = if is_grid { s.row_height.max(160.) } else { 44. };
    let header_h = if is_grid { 42. } else { 36. };
    while i < s.entries.len() {
        let (label, group_count, active_dup_id, active_gk) = if s.duplicate_mode {
            let (id, lbl, cnt) = dup_meta
                .get(&s.entries[i].path)
                .map(|(id, label, count, _, _)| (*id, label.clone(), *count))
                .unwrap_or_else(|| (usize::MAX, String::new(), 0));
            let label = if prev_dup_id != Some(id) {
                lbl
            } else {
                String::new()
            };
            prev_dup_id = Some(id);
            (label, cnt, Some(id), None)
        } else {
            let gk = entry_group_keys[i];
            let cnt = counts.get(&gk).copied().unwrap_or(0);
            let label = if prev_group_key != Some(gk) {
                group_label_from_key(gk, group_mode)
            } else {
                String::new()
            };
            prev_group_key = Some(gk);
            (label, cnt, None, Some(gk))
        };
        let start = i;
        while i < s.entries.len() && i - start < columns {
            let same_group = if s.duplicate_mode {
                let id = dup_meta
                    .get(&s.entries[i].path)
                    .map(|(id, _, _, _, _)| *id)
                    .unwrap_or(usize::MAX);
                Some(id) == active_dup_id
            } else {
                Some(entry_group_keys[i]) == active_gk
            };
            if !same_group {
                break;
            }
            let e = &s.entries[i];
            let edit = s.edits.get(&e.path).cloned().unwrap_or_default();
            let (subtitle, badge_text) = if s.duplicate_mode {
                dup_meta
                    .get(&e.path)
                    .map(|(_, _, _, sub, badge)| (sub.clone(), badge.clone()))
                    .unwrap_or_default()
            } else {
                (String::new(), String::new())
            };
            let year_str = e
                .date
                .map(|d| format!("{:04}", d.with_timezone(&chrono::Local).year()))
                .unwrap_or_default();
            rows.push(ImageRow {
                path: e.path.to_string_lossy().as_ref().into(),
                name: e
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .as_ref()
                    .into(),
                directory: e
                    .path
                    .parent()
                    .unwrap_or(std::path::Path::new(""))
                    .to_string_lossy()
                    .as_ref()
                    .into(),
                format: e.format.as_str().into(),
                date: catalog::date_label(e).into(),
                source: catalog::source_label(e).into(),
                year: year_str.into(),
                video: e.video,
                raw: media::decoder::is_raw(&e.format),
                duration: catalog::duration(e).into(),
                index: i as i32,
                band: bands.len() as i32,
                rating: edit.rating,
                rotation: edit.rotation,
                rejected: edit.rejected,
                paired: !s.duplicate_mode && s.filter.pair && s.pairs.contains_key(&e.path),
                checked: s.selection.is_selected(&e.path),
                subtitle: subtitle.into(),
                badge_text: badge_text.into(),
                thumbnail: thumb_cache_get(&e.path).unwrap_or_default(),
            });
            i += 1;
        }
        let size = row_h + if label.is_empty() { 0. } else { header_h };
        bands.push(LibraryBand {
            count: group_count,
            label: label.into(),
            cells: Rc::new(VecModel::from(rows[start..i].to_vec())).into(),
            offset: y,
            size,
        });
        s.bands.push((start, i, y, size));
        y += size;
    }
    let selected = s.selected.unwrap_or(0);
    let (start, end) = strip_range(selected, rows.len(), s.strip_count);
    let strip = rows
        .iter()
        .skip(start)
        .take(end - start)
        .cloned()
        .collect::<Vec<_>>();
    w.set_filmstrip(Rc::new(VecModel::from(strip)).into());
    w.set_images(Rc::new(VecModel::from(rows)).into());
    w.set_bands(Rc::new(VecModel::from(bands)).into());
    s.model_revision = s.model_revision.wrapping_add(1);
    s.visible_bands = None;
    update_visible_bands(w, s);
    if !w.get_viewer_open() && w.get_active_page() == PAGE_LIBRARY {
        request_visible(s);
    }
    let marks = if s.duplicate_mode {
        Vec::new()
    } else {
        date_marks(&s.entries, &s.bands, w.get_group_mode())
    };
    s.date_offsets = marks.iter().map(|mark| mark.offset).collect();
    w.set_date_marks(Rc::new(VecModel::from(marks)).into());
    update_date_cursor(w, s);
    w.set_library_visible_count(s.entries.len() as i32);
    w.set_library_total_count(s.all.len() as i32);
    w.set_select_mode(s.selection.active);
    w.set_selected_count(s.selection.count() as i32);
    w.set_duplicate_mode(s.duplicate_mode);
    if let Some(ref report) = s.duplicate_report
        && s.duplicate_mode
    {
        let is_similar = report.mode == duplicates::DuplicateModeKind::Similar;
        w.set_duplicate_active_mode_kind(if is_similar { 1 } else { 0 });
        let active_dist = s
            .duplicate_similar_options
            .max_distance
            .min(duplicates::phash::MAX_SIMILAR_DISTANCE);
        w.set_duplicate_active_distance(active_dist as i32);
        w.set_duplicate_active_percent(duplicates::phash::similarity_percent(active_dist) as i32);
        w.set_duplicate_group_count(report.groups.len() as i32);
        w.set_duplicate_file_count(report.total_duplicate_files() as i32);
        let reclaimable = report.total_reclaimable_bytes();
        w.set_duplicate_reclaimable(
            if reclaimable > 0 {
                if is_similar {
                    format!("~{} reclaimable", duplicates::format_bytes(reclaimable))
                } else {
                    format!("{} reclaimable", duplicates::format_bytes(reclaimable))
                }
            } else {
                String::new()
            }
            .into(),
        );
        let scope_label = match s.duplicate_scope_kind {
            duplicates::ScanScopeKind::Selection => {
                format!("from {} selected", report.scanned_files)
            }
            duplicates::ScanScopeKind::Filtered => {
                format!("from {} filtered", report.scanned_files)
            }
            duplicates::ScanScopeKind::EntireFolder => String::new(),
        };
        w.set_duplicate_scope_label(scope_label.into());
        w.set_duplicate_empty_hint(s.duplicate_empty_hint.as_str().into());
    } else {
        w.set_duplicate_group_count(0);
        w.set_duplicate_file_count(0);
        w.set_duplicate_reclaimable("".into());
        w.set_duplicate_scope_label("".into());
        w.set_duplicate_empty_hint("".into());
    }
    super::filter::sync_filter_badges(w, s);
    if !w.get_folder().is_empty() {
        if s.duplicate_mode {
            let group_count = s.duplicate_report.as_ref().map_or(0, |r| r.groups.len());
            let kind = if s
                .duplicate_report
                .as_ref()
                .is_some_and(|r| r.mode == duplicates::DuplicateModeKind::Similar)
            {
                "similar items"
            } else {
                "duplicates"
            };
            w.set_status(
                format!(
                    "{} {kind} in {} {} · {} files in folder",
                    s.entries.len(),
                    group_count,
                    if group_count == 1 { "group" } else { "groups" },
                    s.all.len()
                )
                .into(),
            );
        } else {
            w.set_status(
                format!(
                    "{} items · {} files in folder",
                    s.entries.len(),
                    s.all.len()
                )
                .into(),
            );
        }
    }
    w.set_can_previous(selected > 0);
    w.set_can_next(selected + 1 < s.entries.len());
    w.set_photo_position(
        format!(
            "{} / {}",
            if s.entries.is_empty() {
                0
            } else {
                selected + 1
            },
            s.entries.len()
        )
        .into(),
    );
}
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum GroupKey {
    Flat,
    Unknown,
    Day(i32, u32, u32),
    Month(i32, u32),
    Year(i32),
}

fn group_key(e: &ImageEntry, mode: i32) -> GroupKey {
    if mode == 0 {
        return GroupKey::Flat;
    }
    let Some(date) = e.date else {
        return GroupKey::Unknown;
    };
    let local = date.with_timezone(&chrono::Local);
    match mode {
        2 => GroupKey::Month(local.year(), local.month()),
        3 => GroupKey::Year(local.year()),
        _ => GroupKey::Day(local.year(), local.month(), local.day()),
    }
}

fn month_name(month: u32) -> &'static str {
    match month {
        1 => "January",
        2 => "February",
        3 => "March",
        4 => "April",
        5 => "May",
        6 => "June",
        7 => "July",
        8 => "August",
        9 => "September",
        10 => "October",
        11 => "November",
        12 => "December",
        _ => "",
    }
}

fn group_label_from_key(key: GroupKey, _mode: i32) -> String {
    match key {
        GroupKey::Flat => String::new(),
        GroupKey::Unknown => "Unknown date".into(),
        GroupKey::Day(y, m, d) => format!("{d} {} {y}", month_name(m)),
        GroupKey::Month(y, m) => format!("{} {y}", month_name(m)),
        GroupKey::Year(y) => format!("{y}"),
    }
}

#[cfg(test)]
fn group(e: &ImageEntry, mode: i32) -> String {
    group_label_from_key(group_key(e, mode), mode)
}
pub fn selection(w: &AppWindow, s: &mut State, e: &ImageEntry) {
    let edit = s.edits.get(&e.path).cloned().unwrap_or_default();
    w.set_info(catalog::info(e).into());
    w.set_details(
        Rc::new(VecModel::from(
            catalog::detail_rows(e)
                .into_iter()
                .map(|(label, value)| DetailRow {
                    label: label.into(),
                    value: value.into(),
                })
                .collect::<Vec<_>>(),
        ))
        .into(),
    );
    w.set_media_kind(
        if s.filter.pair && s.pairs.contains_key(&e.path) {
            format!(
                "{} · paired",
                if media::decoder::is_raw(&e.format) {
                    "RAW"
                } else {
                    e.format.as_str()
                }
            )
        } else {
            String::new()
        }
        .into(),
    );
    w.set_rotation(edit.rotation);
    w.set_rating(edit.rating);
    w.set_rejected(edit.rejected);
    w.set_has_pair(s.filter.pair && s.pairs.contains_key(&e.path));
    w.set_action_status("".into());
    position(w, s);
    let (start, end) = strip_range(s.selected.unwrap_or(0), s.entries.len(), s.strip_count);
    request(s, start, end);
}
pub(crate) fn position(w: &AppWindow, s: &State) {
    let selected = s.selected.unwrap_or(0);
    let rows = w.get_images();
    let (start, end) = strip_range(selected, rows.row_count(), s.strip_count);
    let strip = (start..end)
        .filter_map(|i| rows.row_data(i))
        .collect::<Vec<_>>();
    w.set_filmstrip(Rc::new(VecModel::from(strip)).into());
    w.set_can_previous(selected > 0);
    w.set_can_next(selected + 1 < s.entries.len());
    w.set_photo_position(
        format!(
            "{} / {}",
            if s.entries.is_empty() {
                0
            } else {
                selected + 1
            },
            s.entries.len()
        )
        .into(),
    );
}
/// Update one tile in place; decoding a thumbnail must not rebuild the entire library.
pub(crate) fn update_row(w: &AppWindow, s: &State, path: &std::path::Path) {
    let Some(&index) = s.positions.get(path) else {
        return;
    };
    let images = w.get_images();
    let Some(mut row) = images.row_data(index) else {
        return;
    };
    row.thumbnail = thumb_cache_get(path).unwrap_or_default();
    if let Some(edit) = s.edits.get(path) {
        row.rotation = edit.rotation;
        row.rating = edit.rating;
        row.rejected = edit.rejected;
    }
    images.set_row_data(index, row.clone());
    if let Some(band) = w.get_bands().row_data(row.band as usize)
        && let Some(first) = band.cells.row_data(0)
    {
        band.cells
            .set_row_data(index - first.index as usize, row.clone());
    }
    let strip = w.get_filmstrip();
    for i in 0..strip.row_count() {
        if strip.row_data(i).is_some_and(|e| e.index == index as i32) {
            strip.set_row_data(i, row.clone());
        }
    }
}

/// Fast in-place update of a single row's checkbox state (O(1) on non-shift clicks).
pub(crate) fn sync_selection_single(w: &AppWindow, s: &State, path: &Path) {
    w.set_select_mode(s.selection.active);
    w.set_selected_count(s.selection.count() as i32);
    let Some(&index) = s.positions.get(path) else {
        return;
    };
    let images = w.get_images();
    let checked = s.selection.is_selected(path);
    if let Some(mut row) = images.row_data(index)
        && row.checked != checked
    {
        row.checked = checked;
        images.set_row_data(index, row.clone());
        let bands = w.get_bands();
        if let Some(band) = bands.row_data(row.band as usize)
            && let Some(first) = band.cells.row_data(0)
        {
            let cell_idx = index.saturating_sub(first.index as usize);
            band.cells.set_row_data(cell_idx, row);
        }
    }
}

/// Fast in-place update of checkbox state on existing rows without reloading thumbnails.
pub(crate) fn sync_selection_rows(w: &AppWindow, s: &State) {
    w.set_select_mode(s.selection.active);
    w.set_selected_count(s.selection.count() as i32);
    let images = w.get_images();
    let bands = w.get_bands();
    for (index, entry) in s.entries.iter().enumerate() {
        let checked = s.selection.is_selected(&entry.path);
        if let Some(mut row) = images.row_data(index)
            && row.checked != checked
        {
            row.checked = checked;
            images.set_row_data(index, row.clone());
            if let Some(band) = bands.row_data(row.band as usize)
                && let Some(first) = band.cells.row_data(0)
            {
                let cell_idx = index.saturating_sub(first.index as usize);
                band.cells.set_row_data(cell_idx, row);
            }
        }
    }
}
pub(crate) fn request(s: &mut State, start: usize, end: usize) {
    s.wanted = s
        .entries
        .iter()
        .skip(start)
        .take(end.saturating_sub(start).min(100))
        .map(|e| e.path.clone())
        .collect();
    if let Some(queue) = &s.thumb_requests {
        let entries = s
            .entries
            .iter()
            .skip(start)
            .take(end.saturating_sub(start).min(100))
            .filter(|e| !thumb_cache_contains(&e.path) && !s.failed_thumbs.contains(&e.path))
            .cloned()
            .collect::<Vec<_>>();
        queue.submit(s.scan_id, entries);
    }
}

/// Fast in-place vertical reflow when only `row_height` changed (same column count),
/// avoiding rebuilding all `ImageRow`s and `VecModel`s on every 1px window resize drag.
fn reflow_band_heights(w: &AppWindow, s: &mut State) {
    let is_grid = w.get_grid();
    let row_h = if is_grid { s.row_height.max(160.) } else { 44. };
    let header_h = if is_grid { 42. } else { 36. };
    let bands_model = w.get_bands();
    let mut y = 0.0f32;
    for (idx, band_geom) in s.bands.iter_mut().enumerate() {
        if let Some(mut band) = bands_model.row_data(idx) {
            let size = row_h + if band.label.is_empty() { 0. } else { header_h };
            band.offset = y;
            band.size = size;
            bands_model.set_row_data(idx, band);
            band_geom.2 = y;
            band_geom.3 = size;
            y += size;
        }
    }
    if let Some(ref range) = s.visible_bands {
        let visible_model = w.get_visible_bands();
        for (vis_idx, band_idx) in range.clone().enumerate() {
            if let Some(band) = bands_model.row_data(band_idx) {
                visible_model.set_row_data(vis_idx, band);
            }
        }
    }
    let range_changed = update_visible_bands(w, s);
    if range_changed && !w.get_viewer_open() && w.get_active_page() == PAGE_LIBRARY {
        request_visible(s);
    }
    if !s.duplicate_mode {
        let marks = date_marks(&s.entries, &s.bands, w.get_group_mode());
        s.date_offsets = marks.iter().map(|mark| mark.offset).collect();
        w.set_date_marks(Rc::new(VecModel::from(marks)).into());
        update_date_cursor(w, s);
    }
}

pub(crate) fn request_visible(s: &mut State) {
    let range = s.visible_bands.clone().unwrap_or(0..0);
    if let (Some(first), Some(last)) = (
        s.bands.get(range.start),
        range.end.checked_sub(1).and_then(|i| s.bands.get(i)),
    ) {
        let (start, end) = (first.0, last.1);
        s.requested_revision = s.model_revision;
        request(s, start, end);
    }
}

pub(super) fn wire_layout_and_thumbnails(w: &AppWindow, state: &Arc<Mutex<State>>) {
    {
        let weak = w.as_weak();
        let state = state.clone();
        w.on_filmstrip_capacity(move |count| {
            if let Some(w) = weak.upgrade() {
                let mut s = state.lock().unwrap();
                s.strip_count = (count as usize).clamp(1, 100);
                position(&w, &s);
                if w.get_viewer_open() {
                    let (start, end) =
                        strip_range(s.selected.unwrap_or(0), s.entries.len(), s.strip_count);
                    request(&mut s, start, end);
                }
            }
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        w.on_layout_changed(move |columns, height| {
            if let Some(w) = weak.upgrade() {
                let mut s = s.lock().unwrap();
                let columns = columns.max(1) as usize;
                let height = height.clamp(44., 1000.);
                let columns_changed = s.columns != columns;
                if !columns_changed && (s.row_height - height).abs() < 0.01 {
                    return;
                }
                s.columns = columns;
                s.row_height = height;
                if columns_changed || s.bands.is_empty() {
                    models(&w, &mut s);
                } else {
                    reflow_band_heights(&w, &mut s);
                }
                drop(s);
                if columns_changed
                    && !w.get_viewer_open()
                    && w.get_active_page() == PAGE_LIBRARY
                    && w.get_duplicate_modal_phase() == 0
                    && !w.get_duplicate_trash_confirm_open()
                    && w.get_organize_phase() == 0
                    && !w.get_undo_confirm_open()
                {
                    w.invoke_focus_library();
                }
            }
        });
    }
    {
        let s = state.clone();
        let weak = w.as_weak();
        w.on_request_thumbnails(move |y, h| {
            let Some(w) = weak.upgrade() else { return };
            if w.get_viewer_open() || w.get_active_page() != PAGE_LIBRARY {
                return;
            }
            let mut s = s.lock().unwrap();
            s.viewport_top = y.max(0.);
            s.viewport_height = h.max(1.);
            let range_changed = update_visible_bands(&w, &mut s);
            if range_changed || s.requested_revision != s.model_revision || s.wanted.is_empty() {
                request_visible(&mut s);
            }
        });
    }
}

pub(crate) fn strip_range(selected: usize, len: usize, count: usize) -> (usize, usize) {
    let count = if count == 0 { 7 } else { count }.min(len);
    let start = selected
        .saturating_sub(count / 2)
        .min(len.saturating_sub(count));
    (start, start + count)
}

#[cfg(test)]
mod strip_tests {
    use super::strip_range;
    #[test]
    fn strip_fills_available_slots_at_both_ends() {
        assert_eq!(strip_range(0, 248, 19), (0, 19));
        assert_eq!(strip_range(247, 248, 19), (229, 248));
        assert_eq!(strip_range(100, 248, 19), (91, 110));
        assert_eq!(strip_range(2, 3, 19), (0, 3));
        assert_eq!(strip_range(0, 0, 19), (0, 0));
    }
}

/// Use the catalogue's exact geometry instead of an estimated average row height.
fn visible_band_range(
    bands: &[(usize, usize, f32, f32)],
    top: f32,
    height: f32,
) -> std::ops::Range<usize> {
    let start = bands.partition_point(|(_, _, y, h)| y + h < top - 200.);
    let end = bands.partition_point(|(_, _, y, _)| *y <= top + height + 200.);
    start..end.max(start)
}
fn update_visible_bands(w: &AppWindow, s: &mut State) -> bool {
    update_date_cursor(w, s);
    let range = visible_band_range(&s.bands, s.viewport_top, s.viewport_height.max(1.));
    if s.visible_bands.as_ref() == Some(&range) {
        return false;
    }
    let bands = w.get_bands();
    let prev = s.visible_bands.clone();
    s.visible_bands = Some(range.clone());

    // Mutate the existing VecModel incrementally when the visible window slides,
    // so Slint keeps already-visible Thumbnail widgets alive instead of tearing them down.
    let existing_model = w.get_visible_bands();
    if let Some(prev_range) = prev
        && let Some(vec_model) = existing_model
            .as_any()
            .downcast_ref::<VecModel<LibraryBand>>()
        && prev_range.start < range.end
        && range.start < prev_range.end
    {
        // Trim bands that scrolled off the bottom.
        let mut cur_end = prev_range.end;
        while cur_end > range.end {
            cur_end -= 1;
            let len = vec_model.row_count();
            if len > 0 {
                vec_model.remove(len - 1);
            }
        }
        // Trim bands that scrolled off the top.
        let mut cur_start = prev_range.start;
        while cur_start < range.start {
            cur_start += 1;
            if vec_model.row_count() > 0 {
                vec_model.remove(0);
            }
        }
        // Prepend bands that entered at the top.
        let mut insert_at = 0;
        for idx in range.start..cur_start {
            if let Some(band) = bands.row_data(idx) {
                vec_model.insert(insert_at, band);
                insert_at += 1;
            }
        }
        // Append bands that entered at the bottom.
        for idx in cur_end..range.end {
            if let Some(band) = bands.row_data(idx) {
                vec_model.push(band);
            }
        }
        return true;
    }

    let visible = range.filter_map(|i| bands.row_data(i)).collect::<Vec<_>>();
    w.set_visible_bands(Rc::new(VecModel::from(visible)).into());
    true
}

#[cfg(test)]
mod viewport_tests {
    use super::visible_band_range;
    #[test]
    fn exact_geometry_handles_headers_large_jumps_and_empty_catalogues() {
        let bands: Vec<_> = (0..1000)
            .scan(0., |offset, i| {
                let height = if i % 7 == 0 { 80. } else { 44. };
                let band = (i, i + 1, *offset, height);
                *offset += height;
                Some(band)
            })
            .collect();
        for top in [0., 133., 8000., 40000.] {
            let expected = bands
                .iter()
                .enumerate()
                .filter(|(_, (_, _, y, h))| y + h >= top - 200. && *y <= top + 800. + 200.)
                .map(|(i, _)| i)
                .collect::<Vec<_>>();
            assert_eq!(
                visible_band_range(&bands, top, 800.).collect::<Vec<_>>(),
                expected
            );
        }
        assert_eq!(visible_band_range(&[], 0., 800.), 0..0);
    }
}

fn date_marks(
    entries: &[ImageEntry],
    bands: &[(usize, usize, f32, f32)],
    mode: i32,
) -> Vec<DateMark> {
    if !matches!(mode, 2 | 3) {
        return Vec::new();
    }
    let mut marks = Vec::new();
    let mut previous_year = String::new();
    let mut previous_month = String::new();
    for &(start, _, offset, _) in bands {
        let Some(entry) = entries.get(start) else {
            continue;
        };
        let date = entry.date.map(|date| date.with_timezone(&chrono::Local));
        let year = date
            .map(|date| date.format("%Y").to_string())
            .unwrap_or_else(|| "Unknown".into());
        if year != previous_year {
            marks.push(DateMark {
                label: year.as_str().into(),
                title: year.as_str().into(),
                offset,
                index: start as i32,
                major: true,
            });
            previous_year = year;
        }
        if mode == 2
            && let Some(date) = date
        {
            let month = date.format("%B %Y").to_string();
            if month != previous_month {
                marks.push(DateMark {
                    label: date.format("%b").to_string().into(),
                    title: month.as_str().into(),
                    offset,
                    index: start as i32,
                    major: false,
                });
                previous_month = month;
            }
        }
    }
    marks
}
fn update_date_cursor(w: &AppWindow, s: &State) {
    let offsets = &s.date_offsets;
    if offsets.is_empty() {
        w.set_date_cursor(0.);
        return;
    }
    let total = s.bands.last().map_or(0., |b| b.2 + b.3);
    let at_end = s.viewport_top > 0. && s.viewport_top + s.viewport_height >= total - 1.;
    let index = if at_end {
        offsets.len() - 1
    } else {
        offsets
            .partition_point(|y| *y <= s.viewport_top)
            .saturating_sub(1)
    };
    let fraction = offsets.get(index + 1).map_or(0., |next| {
        ((s.viewport_top - offsets[index]) / (next - offsets[index]).max(1.)).clamp(0., 1.)
    });
    w.set_date_cursor(index as f32 + fraction);
}

#[cfg(test)]
mod date_rail_tests {
    use super::*;
    fn entry(date: Option<&str>) -> ImageEntry {
        ImageEntry {
            path: "test.jpg".into(),
            format: "JPEG".into(),
            orientation: 1,
            video: false,
            date: date.map(|d| {
                chrono::DateTime::parse_from_rfc3339(d)
                    .unwrap()
                    .with_timezone(&chrono::Utc)
            }),
            source: "EXIF capture date",
            metadata: std::sync::Arc::new(serde_json::Value::Null),
            file_size: None,
            mtime_ns: None,
        }
    }
    #[test]
    fn months_are_nested_under_years_with_exact_jump_targets() {
        let entries = vec![
            entry(Some("2023-02-12T12:00:00Z")),
            entry(Some("2023-06-12T12:00:00Z")),
            entry(Some("2024-03-12T12:00:00Z")),
            entry(None),
        ];
        let bands = vec![
            (0, 1, 0., 80.),
            (1, 2, 80., 80.),
            (2, 3, 160., 80.),
            (3, 4, 240., 80.),
        ];
        let marks = date_marks(&entries, &bands, 2);
        assert_eq!(
            marks.iter().map(|m| m.label.as_str()).collect::<Vec<_>>(),
            ["2023", "Feb", "Jun", "2024", "Mar", "Unknown"]
        );
        assert_eq!(marks[2].offset, 80.);
        assert_eq!(marks[2].index, 1);
        assert!(!marks[2].major);
        assert!(marks[3].major);
        let years = date_marks(&entries, &bands, 3);
        assert_eq!(
            years.iter().map(|m| m.label.as_str()).collect::<Vec<_>>(),
            ["2023", "2024", "Unknown"]
        );
        assert_eq!(group(&entries[0], 3), "2023");
        assert!(date_marks(&entries, &bands, 0).is_empty());
        assert!(date_marks(&entries, &bands, 1).is_empty());
        let reversed = vec![entries[2].clone(), entries[1].clone(), entries[0].clone()];
        let descending = date_marks(&reversed, &bands[..3], 2);
        assert_eq!(
            descending
                .iter()
                .map(|m| m.label.as_str())
                .collect::<Vec<_>>(),
            ["2024", "Mar", "2023", "Jun", "Feb"]
        );
    }
    #[test]
    fn rating_and_added_sorts_use_app_records_with_missing_dates_last() {
        let mut a = entry(None);
        a.path = "a".into();
        let mut b = entry(None);
        b.path = "b".into();
        let mut c = entry(None);
        c.path = "c".into();
        let mut state = State {
            entries: vec![c, b, a],
            ..Default::default()
        };
        state.edits.insert(
            "a".into(),
            catalog::Edit {
                rating: 5,
                added_at: Some(200),
                ..Default::default()
            },
        );
        state.edits.insert(
            "b".into(),
            catalog::Edit {
                rating: 1,
                added_at: Some(100),
                ..Default::default()
            },
        );
        crate::app::state::sort_entries(&mut state, sorting::Column::Rating, true);
        assert_eq!(
            state
                .entries
                .iter()
                .map(|e| e.path.to_str().unwrap())
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        for descending in [false, true] {
            crate::app::state::sort_entries(&mut state, sorting::Column::Added, descending);
            assert_eq!(
                state.entries[0].path.to_str().unwrap(),
                if descending { "a" } else { "b" }
            );
            assert_eq!(state.entries[2].path.to_str().unwrap(), "c");
        }
    }
}
