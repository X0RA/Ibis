pub mod plan;
mod transfer;
pub mod ui;

pub use plan::*;
pub(crate) use transfer::rename_exclusive_same_fs;

use crate::app::library::records::{
    self as catalog, migrate_ibis_records_in, remove_created_copy_records,
};
use crate::media::ImageEntry;
use std::{
    collections::HashSet,
    fmt, fs, io,
    path::{Path, PathBuf},
    time::SystemTime,
};
use transfer::{
    TransferOutcome, copy_file_no_clobber, ensure_dir_tracked, file_identity, file_sha256,
    is_same_location, move_file_no_clobber, path_exists, unique_group_target_paths,
};

#[derive(Clone, Debug)]
pub struct OrganizeConflictPrompt {
    pub file_name: String,
    pub target_path: String,
    pub renamed_name: String,
    pub existing_size: u64,
    pub incoming_size: u64,
    pub remaining_count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictReplyAction {
    Rename,
    Skip,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrganizeConflictReply {
    pub action: ConflictReplyAction,
    pub apply_to_all: bool,
}

/// Coordinates per-file filename conflict prompts between the organize worker thread and the UI.
pub type OrganizeConflictGate = crate::fileops::ConflictGate<OrganizeConflictReply>;

#[derive(Clone)]
pub struct OrganizeUndoItem {
    pub source: PathBuf,
    pub target: PathBuf,
    pub target_size: u64,
    pub target_modified: Option<SystemTime>,
    pub target_identity: Option<(u64, u64)>,
    pub target_sha256: Option<[u8; 32]>,
    pub target_change_stamp: u64,
    pub created_edit_record: bool,
    pub created_added_record: bool,
    pub entry: ImageEntry,
    pub edit: Option<catalog::Edit>,
}

impl fmt::Debug for OrganizeUndoItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OrganizeUndoItem")
            .field("source", &self.source)
            .field("target", &self.target)
            .field("target_size", &self.target_size)
            .field("target_modified", &self.target_modified)
            .field("target_identity", &self.target_identity)
            .field("entry", &self.entry.path)
            .field("has_edit", &self.edit.is_some())
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct OrganizeUndoRecord {
    pub action: OrganizeAction,
    pub destination: PathBuf,
    pub items: Vec<OrganizeUndoItem>,
    pub created_dirs: Vec<PathBuf>,
}

#[derive(Clone, Debug, Default)]
pub struct OrganizeSummary {
    pub action: OrganizeAction,
    pub destination: PathBuf,
    pub succeeded: usize,
    pub renamed: usize,
    pub skipped: usize,
    pub failed: usize,
    pub cancelled: bool,
    pub first_error: Option<String>,
    pub undo: Option<OrganizeUndoRecord>,
}

#[derive(Clone, Debug)]
pub enum OrganizeEvent {
    Progress {
        completed: usize,
        total: usize,
        current_name: String,
    },
    Conflict(OrganizeConflictPrompt),
    Done(OrganizeSummary),
}

fn is_strictly_inside(dir: &Path, root: &Path) -> bool {
    if root.as_os_str().is_empty() || dir == root {
        return false;
    }
    if dir.starts_with(root) {
        return true;
    }
    match (fs::canonicalize(dir), fs::canonicalize(root)) {
        (Ok(cd), Ok(cr)) => cd != cr && cd.starts_with(&cr),
        _ => false,
    }
}

fn cleanup_empty_source_dirs<G>(
    source_dirs: &HashSet<PathBuf>,
    source_root: &Path,
    make_guard: &impl Fn(Vec<PathBuf>) -> G,
) {
    if source_root.as_os_str().is_empty() {
        return;
    }
    let mut sorted: Vec<&PathBuf> = source_dirs.iter().collect();
    sorted.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));

    for dir in sorted {
        let mut current = dir.as_path();
        while is_strictly_inside(current, source_root) {
            let _guard = make_guard(vec![current.to_path_buf()]);
            match fs::remove_dir(current) {
                Ok(()) => match current.parent() {
                    Some(parent) => current = parent,
                    None => break,
                },
                Err(_) => break,
            }
        }
    }
}

pub fn run_organize<G>(
    plan: &[PlannedItem],
    config: &OrganizeConfig,
    conflict_gate: &OrganizeConflictGate,
    is_cancelled: impl Fn() -> bool,
    emit: impl Fn(OrganizeEvent),
    make_guard: impl Fn(Vec<PathBuf>) -> G,
) -> OrganizeSummary {
    run_organize_in(
        plan,
        config,
        &crate::paths::data_dir(),
        conflict_gate,
        is_cancelled,
        emit,
        make_guard,
    )
}

fn run_organize_in<G>(
    plan: &[PlannedItem],
    config: &OrganizeConfig,
    data_dir: &Path,
    conflict_gate: &OrganizeConflictGate,
    is_cancelled: impl Fn() -> bool,
    emit: impl Fn(OrganizeEvent),
    make_guard: impl Fn(Vec<PathBuf>) -> G,
) -> OrganizeSummary {
    let total = plan.len();
    let mut summary = OrganizeSummary {
        action: config.action,
        destination: config.destination.clone(),
        ..OrganizeSummary::default()
    };
    let mut created_dirs = Vec::new();
    let mut created_set = HashSet::new();
    let mut undo_items = Vec::new();
    let mut moved_source_dirs = HashSet::new();
    let mut remembered_action: Option<ConflictReplyAction> = None;

    let mut idx = 0usize;
    while idx < total {
        if is_cancelled() {
            summary.cancelled = true;
            break;
        }

        // Group contiguous items sharing a `pair_group` so RAW+JPEG pairs resolve conflicts together.
        let unit_end = if let Some(group_id) = plan[idx].pair_group {
            let mut end = idx + 1;
            while end < total && plan[end].pair_group == Some(group_id) {
                end += 1;
            }
            end
        } else {
            idx + 1
        };
        let unit = &plan[idx..unit_end];

        let mut file_names = Vec::with_capacity(unit.len());
        let mut missing_name = false;
        for item in unit {
            match item.entry.path.file_name() {
                Some(name) => file_names.push(name.to_string_lossy().into_owned()),
                None => {
                    summary.failed += 1;
                    if summary.first_error.is_none() {
                        summary.first_error =
                            Some(format!("Missing filename: {}", item.entry.path.display()));
                    }
                    missing_name = true;
                }
            }
        }
        if missing_name {
            idx = unit_end;
            continue;
        }

        let primary_name = file_names[0].clone();
        emit(OrganizeEvent::Progress {
            completed: idx,
            total,
            current_name: primary_name.clone(),
        });

        let target_dir = if unit[0].relative_dir.as_os_str().is_empty() {
            config.destination.clone()
        } else {
            config.destination.join(&unit[0].relative_dir)
        };
        let mut targets: Vec<PathBuf> = file_names.iter().map(|n| target_dir.join(n)).collect();

        if config.action == OrganizeAction::Move
            && unit
                .iter()
                .zip(targets.iter())
                .all(|(item, tgt)| is_same_location(&item.entry.path, tgt))
        {
            summary.skipped += unit.len();
            idx = unit_end;
            emit(OrganizeEvent::Progress {
                completed: idx,
                total,
                current_name: primary_name,
            });
            continue;
        }

        let mut was_renamed = false;
        let mut aborted = false;

        loop {
            if is_cancelled() {
                summary.cancelled = true;
                aborted = true;
                break;
            }

            if let Some(conflict_pos) = targets.iter().position(|t| path_exists(t)) {
                let conflict_name = &file_names[conflict_pos];
                let conflict_target = &targets[conflict_pos];
                let conflict_src = &unit[conflict_pos].entry.path;
                let action = match config.collision {
                    CollisionPolicy::Rename => ConflictReplyAction::Rename,
                    CollisionPolicy::Skip => ConflictReplyAction::Skip,
                    CollisionPolicy::Ask => {
                        if let Some(remembered) = remembered_action {
                            remembered
                        } else {
                            let renamed_paths = unique_group_target_paths(&target_dir, &file_names);
                            let renamed_name = renamed_paths[conflict_pos]
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| conflict_name.clone());
                            let existing_size =
                                fs::metadata(conflict_target).map(|m| m.len()).unwrap_or(0);
                            let incoming_size =
                                fs::metadata(conflict_src).map(|m| m.len()).unwrap_or(0);
                            emit(OrganizeEvent::Conflict(OrganizeConflictPrompt {
                                file_name: conflict_name.clone(),
                                target_path: conflict_target.to_string_lossy().into_owned(),
                                renamed_name,
                                existing_size,
                                incoming_size,
                                remaining_count: total.saturating_sub(unit_end),
                            }));
                            let Some(reply) = conflict_gate.wait(&is_cancelled) else {
                                summary.cancelled = true;
                                aborted = true;
                                break;
                            };
                            if reply.apply_to_all {
                                remembered_action = Some(reply.action);
                            }
                            reply.action
                        }
                    }
                };

                match action {
                    ConflictReplyAction::Skip => {
                        summary.skipped += unit.len();
                        break;
                    }
                    ConflictReplyAction::Rename => {
                        targets = unique_group_target_paths(&target_dir, &file_names);
                        was_renamed = true;
                    }
                }
            }

            let mut guard_paths = Vec::with_capacity(unit.len() * 2);
            for (item, tgt) in unit.iter().zip(targets.iter()) {
                guard_paths.push(item.entry.path.clone());
                guard_paths.push(tgt.clone());
            }
            let _guard = make_guard(guard_paths);
            if let Err(err) = ensure_dir_tracked(&target_dir, &mut created_dirs, &mut created_set) {
                summary.failed += unit.len();
                if summary.first_error.is_none() {
                    summary.first_error = Some(format!("{primary_name}: {err}"));
                }
                break;
            }

            let mut completed_in_unit: Vec<(usize, Option<[u8; 32]>)> =
                Vec::with_capacity(unit.len());
            let mut hit_collision = false;
            let mut unit_err: Option<(String, io::Error)> = None;

            for (u_i, (item, target)) in unit.iter().zip(targets.iter()).enumerate() {
                let src = &item.entry.path;
                let op_result = match config.action {
                    OrganizeAction::Move => move_file_no_clobber(src, target),
                    OrganizeAction::Copy => copy_file_no_clobber(src, target),
                };
                match op_result {
                    Ok(TransferOutcome::AlreadyExists) => {
                        hit_collision = true;
                        break;
                    }
                    Ok(TransferOutcome::Done { sha256 }) => {
                        completed_in_unit.push((u_i, sha256));
                    }
                    Err(err) => {
                        unit_err = Some((file_names[u_i].clone(), err));
                        break;
                    }
                }
            }

            if hit_collision {
                // Roll back earlier member(s) in this pair if the second member raced on AlreadyExists.
                for (u_i, _) in completed_in_unit.iter().rev() {
                    let src = &unit[*u_i].entry.path;
                    let target = &targets[*u_i];
                    match config.action {
                        OrganizeAction::Move => {
                            let _ = move_file_no_clobber(target, src);
                        }
                        OrganizeAction::Copy => {
                            let _ = fs::remove_file(target);
                        }
                    }
                }
                continue;
            }

            for (u_i, sha256) in completed_in_unit {
                let item = &unit[u_i];
                let src = &item.entry.path;
                let target = &targets[u_i];
                let migrated = migrate_ibis_records_in(
                    data_dir,
                    src,
                    target,
                    config.action == OrganizeAction::Copy,
                );
                let target_meta = fs::symlink_metadata(target).ok();
                let target_size = target_meta.as_ref().map(|m| m.len()).unwrap_or(0);
                let target_modified = target_meta.as_ref().and_then(|m| m.modified().ok());
                let target_identity = target_meta.as_ref().and_then(file_identity);
                let target_change_stamp = target_meta
                    .as_ref()
                    .map(crate::media::scanner::file_change_stamp)
                    .unwrap_or(0);
                undo_items.push(OrganizeUndoItem {
                    source: src.clone(),
                    target: target.clone(),
                    target_size,
                    target_modified,
                    target_identity,
                    target_sha256: sha256,
                    target_change_stamp,
                    created_edit_record: migrated.created_edit,
                    created_added_record: migrated.created_added,
                    entry: item.entry.clone(),
                    edit: Some(item.edit.clone()),
                });
                if config.action == OrganizeAction::Move
                    && let Some(parent) = src.parent()
                {
                    moved_source_dirs.insert(parent.to_path_buf());
                }
                summary.succeeded += 1;
                if was_renamed {
                    summary.renamed += 1;
                }
            }

            if let Some((err_name, err)) = unit_err {
                summary.failed += 1;
                if summary.first_error.is_none() {
                    summary.first_error = Some(format!("{err_name}: {err}"));
                }
            }
            break;
        }

        if aborted {
            break;
        }

        idx = unit_end;
        emit(OrganizeEvent::Progress {
            completed: idx,
            total,
            current_name: primary_name,
        });
    }

    if config.action == OrganizeAction::Move && config.remove_empty_dirs {
        cleanup_empty_source_dirs(&moved_source_dirs, &config.source_root, &make_guard);
    }

    if !undo_items.is_empty() {
        summary.undo = Some(OrganizeUndoRecord {
            action: config.action,
            destination: config.destination.clone(),
            items: undo_items,
            created_dirs,
        });
    }

    emit(OrganizeEvent::Done(summary.clone()));
    summary
}

#[derive(Clone, Debug, Default)]
pub struct UndoOrganizeResult {
    pub restored: usize,
    pub skipped: usize,
    pub failed: usize,
    pub first_error: Option<String>,
    pub moved_back: Vec<(PathBuf, PathBuf)>,
    pub removed_copies: Vec<PathBuf>,
    pub remaining_items: Vec<OrganizeUndoItem>,
}

fn verify_undo_target(item: &OrganizeUndoItem) -> bool {
    let Ok(meta) = fs::symlink_metadata(&item.target) else {
        return false;
    };
    if meta.is_symlink() || meta.len() != item.target_size {
        return false;
    }
    if let Some(expected_id) = item.target_identity
        && file_identity(&meta) != Some(expected_id)
    {
        return false;
    }
    if let Some(expected_mtime) = item.target_modified
        && meta.modified().ok() != Some(expected_mtime)
    {
        return false;
    }
    if item.target_change_stamp != 0 {
        if crate::media::scanner::file_change_stamp(&meta) == item.target_change_stamp {
            return true;
        }
        // Harmless metadata/xattr edits change ctime without modifying file contents;
        // if we recorded a content SHA-256, fall through to verify bytes directly.
        if item.target_sha256.is_none() {
            return false;
        }
    }
    if let Some(expected_sha256) = item.target_sha256 {
        return file_sha256(&item.target).is_ok_and(|actual| actual == expected_sha256);
    }
    true
}

pub fn undo_organize<G>(
    record: &OrganizeUndoRecord,
    make_guard: impl Fn(Vec<PathBuf>) -> G,
) -> UndoOrganizeResult {
    undo_organize_in(record, &crate::paths::data_dir(), make_guard)
}

fn undo_organize_in<G>(
    record: &OrganizeUndoRecord,
    data_dir: &Path,
    make_guard: impl Fn(Vec<PathBuf>) -> G,
) -> UndoOrganizeResult {
    let mut result = UndoOrganizeResult::default();

    match record.action {
        OrganizeAction::Move => {
            for item in record.items.iter().rev() {
                if path_exists(&item.source) || !verify_undo_target(item) {
                    result.skipped += 1;
                    result.remaining_items.push(item.clone());
                    continue;
                }
                if let Some(parent) = item.source.parent()
                    && !parent.exists()
                    && let Err(err) = fs::create_dir_all(parent)
                {
                    result.failed += 1;
                    if result.first_error.is_none() {
                        result.first_error = Some(err.to_string());
                    }
                    result.remaining_items.push(item.clone());
                    continue;
                }

                let op = {
                    let _guard = make_guard(vec![item.target.clone(), item.source.clone()]);
                    move_file_no_clobber(&item.target, &item.source)
                };

                match op {
                    Ok(TransferOutcome::Done { .. }) => {
                        migrate_ibis_records_in(data_dir, &item.target, &item.source, false);
                        result.restored += 1;
                        result
                            .moved_back
                            .push((item.target.clone(), item.source.clone()));
                    }
                    Ok(TransferOutcome::AlreadyExists) => {
                        result.skipped += 1;
                        result.remaining_items.push(item.clone());
                    }
                    Err(err) => {
                        result.failed += 1;
                        if result.first_error.is_none() {
                            result.first_error = Some(err.to_string());
                        }
                        result.remaining_items.push(item.clone());
                    }
                }
            }
        }
        OrganizeAction::Copy => {
            for item in record.items.iter().rev() {
                if !verify_undo_target(item) {
                    result.skipped += 1;
                    result.remaining_items.push(item.clone());
                    continue;
                }

                let op = {
                    let _guard = make_guard(vec![item.target.clone()]);
                    fs::remove_file(&item.target)
                };
                match op {
                    Ok(()) => {
                        remove_created_copy_records(data_dir, item);
                        result.restored += 1;
                        result.removed_copies.push(item.target.clone());
                    }
                    Err(err) => {
                        result.failed += 1;
                        if result.first_error.is_none() {
                            result.first_error = Some(err.to_string());
                        }
                        result.remaining_items.push(item.clone());
                    }
                }
            }
        }
    }

    result.remaining_items.reverse();
    for dir in record.created_dirs.iter().rev() {
        let _guard = make_guard(vec![dir.clone()]);
        let _ = fs::remove_dir(dir);
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::library::catalog;
    use chrono::TimeZone;
    use chrono::{DateTime, Local, Utc};
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::{collections::HashMap, sync::Arc, time::Duration};

    fn make_entry(
        path: PathBuf,
        format: &str,
        video: bool,
        orientation: u8,
        date: Option<DateTime<Utc>>,
        metadata: serde_json::Value,
    ) -> ImageEntry {
        ImageEntry {
            path,
            format: format.to_string(),
            orientation,
            video,
            date,
            metadata: std::sync::Arc::new(metadata),
            source: "test",
            file_size: None,
            mtime_ns: None,
        }
    }

    #[test]
    fn sanitize_segment_strips_illegal_chars_and_handles_fallbacks() {
        assert_eq!(
            sanitize_segment("Canon / EOS: R5*", "Fallback"),
            "Canon EOS R5"
        );
        assert_eq!(
            sanitize_segment("  ..  ", "Unknown camera"),
            "Unknown camera"
        );
        assert_eq!(sanitize_segment(".", "Other"), "Other");
        assert_eq!(sanitize_segment("..", "Other"), "Other");
        assert_eq!(sanitize_segment("../etc/passwd", "Other"), "etc passwd");
        assert_eq!(
            sanitize_segment("  Sony\t\nA7 IV  ...", "Unknown camera"),
            "Sony A7 IV"
        );
        assert_eq!(sanitize_segment("foo..bar", "Other"), "foo..bar");
    }

    #[test]
    fn all_eight_axes_and_combinations_and_fallbacks() {
        let dt = Local
            .with_ymd_and_hms(2026, 11, 25, 14, 30, 0)
            .single()
            .unwrap()
            .with_timezone(&Utc);

        let photo = make_entry(
            PathBuf::from("/src/IMG_001.JPG"),
            "jpeg",
            false,
            1,
            Some(dt),
            json!({
                "Make": "Fujifilm",
                "Model": "X-T5",
                "ImageWidth": 6240,
                "ImageHeight": 4160,
            }),
        );
        let raw = make_entry(
            PathBuf::from("/src/IMG_001.RAF"),
            "RAF",
            false,
            6, // rotated 90 deg -> portrait
            Some(dt),
            json!({
                "ImageWidth": 6240,
                "ImageHeight": 4160,
            }),
        );
        let video = make_entry(
            PathBuf::from("/src/CLIP.MOV"),
            "MOV",
            true,
            1,
            None,
            json!({
                "ImageWidth": 1080,
                "ImageHeight": 1080,
            }),
        );
        let bare = make_entry(
            PathBuf::from("/src/BARE.BIN"),
            "",
            false,
            1,
            None,
            json!({}),
        );

        let rated_5 = catalog::Edit {
            rating: 5,
            ..Default::default()
        };
        let rated_1 = catalog::Edit {
            rating: 1,
            ..Default::default()
        };
        let rejected = catalog::Edit {
            rating: 4,
            rejected: true,
            ..Default::default()
        };
        let unrated = catalog::Edit::default();

        let cfg = |primary, secondary, date_format| OrganizeConfig {
            primary,
            secondary,
            date_format,
            ..OrganizeConfig::default()
        };

        // Enum index roundtrips
        for i in 0..=1 {
            assert_eq!(OrganizeAction::from_index(i).index(), i);
        }
        for i in 0..=7 {
            assert_eq!(OrganizeAxis::from_index(i).index(), i);
        }
        for i in 0..=5 {
            assert_eq!(DateFormat::from_index(i).index(), i);
        }
        for i in 0..=2 {
            assert_eq!(CollisionPolicy::from_index(i).index(), i);
        }

        // None
        assert_eq!(
            relative_subfolder(
                &photo,
                &unrated,
                &cfg(
                    OrganizeAxis::None,
                    OrganizeAxis::None,
                    DateFormat::YearMonth
                ),
            ),
            PathBuf::new()
        );

        // Date formats
        assert_eq!(
            relative_subfolder(
                &photo,
                &unrated,
                &cfg(OrganizeAxis::Date, OrganizeAxis::None, DateFormat::Year),
            ),
            PathBuf::from("2026")
        );
        assert_eq!(
            relative_subfolder(
                &photo,
                &unrated,
                &cfg(
                    OrganizeAxis::Date,
                    OrganizeAxis::None,
                    DateFormat::YearMonth
                ),
            ),
            PathBuf::from("2026/11")
        );
        assert_eq!(
            relative_subfolder(
                &photo,
                &unrated,
                &cfg(
                    OrganizeAxis::Date,
                    OrganizeAxis::None,
                    DateFormat::YearMonthName,
                ),
            ),
            PathBuf::from("2026/11 - November")
        );
        assert_eq!(
            relative_subfolder(
                &photo,
                &unrated,
                &cfg(
                    OrganizeAxis::Date,
                    OrganizeAxis::None,
                    DateFormat::YearMonthFlat,
                ),
            ),
            PathBuf::from("2026-11")
        );
        assert_eq!(
            relative_subfolder(
                &photo,
                &unrated,
                &cfg(OrganizeAxis::Date, OrganizeAxis::None, DateFormat::Date),
            ),
            PathBuf::from("2026-11-25")
        );
        assert_eq!(
            relative_subfolder(
                &photo,
                &unrated,
                &cfg(
                    OrganizeAxis::Date,
                    OrganizeAxis::None,
                    DateFormat::YearMonthDay,
                ),
            ),
            PathBuf::from("2026/11/25")
        );
        assert_eq!(
            relative_subfolder(
                &video,
                &unrated,
                &cfg(
                    OrganizeAxis::Date,
                    OrganizeAxis::None,
                    DateFormat::YearMonth
                ),
            ),
            PathBuf::from("Unknown date")
        );

        // Camera
        assert_eq!(
            relative_subfolder(
                &photo,
                &unrated,
                &cfg(
                    OrganizeAxis::Camera,
                    OrganizeAxis::None,
                    DateFormat::YearMonth
                ),
            ),
            PathBuf::from("Fujifilm X-T5")
        );
        assert_eq!(
            relative_subfolder(
                &bare,
                &unrated,
                &cfg(
                    OrganizeAxis::Camera,
                    OrganizeAxis::None,
                    DateFormat::YearMonth
                ),
            ),
            PathBuf::from("Unknown camera")
        );

        // MediaType
        assert_eq!(
            relative_subfolder(
                &photo,
                &unrated,
                &cfg(
                    OrganizeAxis::MediaType,
                    OrganizeAxis::None,
                    DateFormat::YearMonth,
                ),
            ),
            PathBuf::from("Photos")
        );
        assert_eq!(
            relative_subfolder(
                &raw,
                &unrated,
                &cfg(
                    OrganizeAxis::MediaType,
                    OrganizeAxis::None,
                    DateFormat::YearMonth,
                ),
            ),
            PathBuf::from("RAW")
        );
        assert_eq!(
            relative_subfolder(
                &video,
                &unrated,
                &cfg(
                    OrganizeAxis::MediaType,
                    OrganizeAxis::None,
                    DateFormat::YearMonth,
                ),
            ),
            PathBuf::from("Videos")
        );

        // Format
        assert_eq!(
            relative_subfolder(
                &photo,
                &unrated,
                &cfg(
                    OrganizeAxis::Format,
                    OrganizeAxis::None,
                    DateFormat::YearMonth
                ),
            ),
            PathBuf::from("JPEG")
        );
        assert_eq!(
            relative_subfolder(
                &bare,
                &unrated,
                &cfg(
                    OrganizeAxis::Format,
                    OrganizeAxis::None,
                    DateFormat::YearMonth
                ),
            ),
            PathBuf::from("Other")
        );

        // Rating
        assert_eq!(
            relative_subfolder(
                &photo,
                &rated_5,
                &cfg(
                    OrganizeAxis::Rating,
                    OrganizeAxis::None,
                    DateFormat::YearMonth
                ),
            ),
            PathBuf::from("5 Stars")
        );
        assert_eq!(
            relative_subfolder(
                &photo,
                &rated_1,
                &cfg(
                    OrganizeAxis::Rating,
                    OrganizeAxis::None,
                    DateFormat::YearMonth
                ),
            ),
            PathBuf::from("1 Star")
        );
        assert_eq!(
            relative_subfolder(
                &photo,
                &rejected,
                &cfg(
                    OrganizeAxis::Rating,
                    OrganizeAxis::None,
                    DateFormat::YearMonth
                ),
            ),
            PathBuf::from("Rejected")
        );
        assert_eq!(
            relative_subfolder(
                &photo,
                &unrated,
                &cfg(
                    OrganizeAxis::Rating,
                    OrganizeAxis::None,
                    DateFormat::YearMonth
                ),
            ),
            PathBuf::from("Unrated")
        );

        // Orientation & Resolution (respecting EXIF orientation swap)
        assert_eq!(
            relative_subfolder(
                &photo,
                &unrated,
                &cfg(
                    OrganizeAxis::Orientation,
                    OrganizeAxis::None,
                    DateFormat::YearMonth,
                ),
            ),
            PathBuf::from("Landscape")
        );
        assert_eq!(
            relative_subfolder(
                &raw,
                &unrated,
                &cfg(
                    OrganizeAxis::Orientation,
                    OrganizeAxis::None,
                    DateFormat::YearMonth,
                ),
            ),
            PathBuf::from("Portrait")
        );
        assert_eq!(
            relative_subfolder(
                &video,
                &unrated,
                &cfg(
                    OrganizeAxis::Orientation,
                    OrganizeAxis::None,
                    DateFormat::YearMonth,
                ),
            ),
            PathBuf::from("Square")
        );
        assert_eq!(
            relative_subfolder(
                &bare,
                &unrated,
                &cfg(
                    OrganizeAxis::Orientation,
                    OrganizeAxis::None,
                    DateFormat::YearMonth,
                ),
            ),
            PathBuf::from("Unknown orientation")
        );
        assert_eq!(
            relative_subfolder(
                &raw,
                &unrated,
                &cfg(
                    OrganizeAxis::Resolution,
                    OrganizeAxis::None,
                    DateFormat::YearMonth,
                ),
            ),
            PathBuf::from("4160x6240")
        );
        assert_eq!(
            relative_subfolder(
                &bare,
                &unrated,
                &cfg(
                    OrganizeAxis::Resolution,
                    OrganizeAxis::None,
                    DateFormat::YearMonth,
                ),
            ),
            PathBuf::from("Unknown resolution")
        );

        // Combination & duplicate axis dedup
        assert_eq!(
            relative_subfolder(
                &photo,
                &rated_5,
                &cfg(
                    OrganizeAxis::Date,
                    OrganizeAxis::Camera,
                    DateFormat::YearMonth
                ),
            ),
            PathBuf::from("2026/11/Fujifilm X-T5")
        );
        assert_eq!(
            relative_subfolder(
                &photo,
                &rated_5,
                &cfg(
                    OrganizeAxis::Camera,
                    OrganizeAxis::Camera,
                    DateFormat::YearMonth
                ),
            ),
            PathBuf::from("Fujifilm X-T5")
        );
    }

    #[test]
    fn preview_expands_pairs_in_same_subfolder_and_counts_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let dt = Local
            .with_ymd_and_hms(2026, 5, 10, 10, 0, 0)
            .single()
            .unwrap()
            .with_timezone(&Utc);

        let jpg_path = dir.path().join("IMG_001.JPG");
        let raw_path = dir.path().join("IMG_001.RAF");
        let existing_dir = dir.path().join("2026/05/Photos");
        fs::create_dir_all(&existing_dir).unwrap();
        let already_path = existing_dir.join("IMG_002.JPG");

        fs::write(&jpg_path, vec![1u8; 100]).unwrap();
        fs::write(&raw_path, vec![2u8; 250]).unwrap();
        fs::write(&already_path, vec![3u8; 50]).unwrap();

        let jpg = make_entry(jpg_path.clone(), "JPEG", false, 1, Some(dt), json!({}));
        let raw = make_entry(raw_path.clone(), "RAF", false, 1, Some(dt), json!({}));
        let already = make_entry(already_path.clone(), "JPEG", false, 1, Some(dt), json!({}));

        let all = vec![jpg.clone(), raw.clone(), already.clone()];
        let pairs = catalog::pairs(&all);
        let edits = HashMap::new();

        let config = OrganizeConfig {
            destination: dir.path().to_path_buf(),
            primary: OrganizeAxis::Date,
            secondary: OrganizeAxis::MediaType,
            date_format: DateFormat::YearMonth,
            include_pairs: true,
            ..OrganizeConfig::default()
        };

        // Select only jpg and already; raw should be included via pair and inherit Photos subfolder.
        let selected = vec![
            (&jpg, catalog::Edit::default()),
            (&already, catalog::Edit::default()),
        ];
        let preview = build_preview(&selected, &pairs, &all, &edits, &config);

        assert_eq!(preview.file_count, 3);
        assert_eq!(preview.total_bytes, 400);
        assert_eq!(preview.subfolder_count, 1);
        assert_eq!(preview.unchanged_count, 1);
        assert_eq!(
            preview.examples,
            vec![
                "IMG_001.JPG \u{2192} 2026/05/Photos/IMG_001.JPG",
                "IMG_001.RAF \u{2192} 2026/05/Photos/IMG_001.RAF",
                "IMG_002.JPG \u{2192} 2026/05/Photos/IMG_002.JPG",
            ]
        );
    }

    #[test]
    fn move_migrates_edits_cleans_empty_dirs_and_undoes_safely() {
        let tmp = tempfile::tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let nested = src_root.join("shoot/day1");
        let dest = tmp.path().join("dest");
        let data_dir = tmp.path().join("data");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&dest).unwrap();

        let src_file = nested.join("IMG_100.JPG");
        fs::write(&src_file, b"photo-bytes-123").unwrap();
        let fixed_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs::OpenOptions::new()
            .write(true)
            .open(&src_file)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(fixed_time))
            .unwrap();
        let orig_mtime = fs::metadata(&src_file).unwrap().modified().unwrap();

        // Seed Ibis edit + added records
        let src_key = catalog::key(&src_file);
        fs::create_dir_all(data_dir.join("added")).unwrap();
        fs::write(
            data_dir.join(format!("{src_key}.json")),
            r#"{"rating":4,"rejected":false,"rotation":1}"#,
        )
        .unwrap();
        fs::write(data_dir.join("added").join(&src_key), "123456").unwrap();

        let dt = Local
            .with_ymd_and_hms(2026, 7, 4, 9, 0, 0)
            .single()
            .unwrap()
            .with_timezone(&Utc);
        let entry = make_entry(src_file.clone(), "JPEG", false, 1, Some(dt), json!({}));
        let edit = catalog::Edit {
            rating: 4,
            rotation: 1,
            ..Default::default()
        };

        let config = OrganizeConfig {
            action: OrganizeAction::Move,
            destination: dest.clone(),
            primary: OrganizeAxis::Date,
            secondary: OrganizeAxis::None,
            date_format: DateFormat::YearMonth,
            include_pairs: false,
            collision: CollisionPolicy::Rename,
            remove_empty_dirs: true,
            source_root: src_root.clone(),
        };

        let plan = plan_items(
            &[(&entry, edit)],
            &HashMap::new(),
            std::slice::from_ref(&entry),
            &HashMap::new(),
            &config,
        );
        let gate = OrganizeConflictGate::new();
        let summary = run_organize_in(&plan, &config, &data_dir, &gate, || false, |_| {}, |_| ());

        let moved_path = dest.join("2026/07/IMG_100.JPG");
        assert_eq!(summary.succeeded, 1);
        assert_eq!(summary.failed, 0);
        assert!(!src_file.exists());
        assert!(moved_path.exists());
        assert_eq!(fs::read(&moved_path).unwrap(), b"photo-bytes-123");
        assert_eq!(
            fs::metadata(&moved_path).unwrap().modified().unwrap(),
            orig_mtime
        );

        // Empty nested dirs removed, but source_root stays intact.
        assert!(!nested.exists());
        assert!(!src_root.join("shoot").exists());
        assert!(src_root.exists());

        // Ibis edit records migrated to destination key.
        let dst_key = catalog::key(&moved_path);
        assert!(!data_dir.join(format!("{src_key}.json")).exists());
        assert!(data_dir.join(format!("{dst_key}.json")).exists());
        assert!(data_dir.join("added").join(&dst_key).exists());

        let record = summary.undo.expect("undo record expected");
        let undo_res = undo_organize_in(&record, &data_dir, |_| ());
        assert_eq!(undo_res.restored, 1);
        assert_eq!(undo_res.skipped, 0);
        assert!(src_file.exists());
        assert!(!moved_path.exists());
        assert!(!dest.join("2026/07").exists());
        assert!(!dest.join("2026").exists());
        assert!(dest.exists());
        assert!(data_dir.join(format!("{src_key}.json")).exists());
        assert!(!data_dir.join(format!("{dst_key}.json")).exists());
    }

    #[test]
    fn undo_move_refuses_to_overwrite_new_file_at_source() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        let dest_dir = tmp.path().join("dest");
        let data_dir = tmp.path().join("data");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();

        let src_file = src_dir.join("A.JPG");
        fs::write(&src_file, b"original").unwrap();

        let entry = make_entry(src_file.clone(), "JPEG", false, 1, None, json!({}));
        let config = OrganizeConfig {
            action: OrganizeAction::Move,
            destination: dest_dir.clone(),
            primary: OrganizeAxis::None,
            secondary: OrganizeAxis::None,
            source_root: src_dir.clone(),
            ..OrganizeConfig::default()
        };
        let plan = plan_items(
            &[(&entry, catalog::Edit::default())],
            &HashMap::new(),
            std::slice::from_ref(&entry),
            &HashMap::new(),
            &config,
        );
        let gate = OrganizeConflictGate::new();
        let summary = run_organize_in(&plan, &config, &data_dir, &gate, || false, |_| {}, |_| ());
        let record = summary.undo.unwrap();

        // A brand-new file appears at the original source path before undo.
        fs::write(&src_file, b"newer-file").unwrap();

        let undo_res = undo_organize_in(&record, &data_dir, |_| ());
        assert_eq!(undo_res.restored, 0);
        assert_eq!(undo_res.skipped, 1);
        assert_eq!(fs::read(&src_file).unwrap(), b"newer-file");
        assert!(dest_dir.join("A.JPG").exists());
    }

    #[test]
    fn copy_and_undo_copy_skips_modified_files() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        let dest_dir = tmp.path().join("dest");
        let data_dir = tmp.path().join("data");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();

        let file_a = src_dir.join("A.JPG");
        let file_b = src_dir.join("B.JPG");
        fs::write(&file_a, b"aaaa").unwrap();
        fs::write(&file_b, b"bbbb").unwrap();
        let fixed_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs::OpenOptions::new()
            .write(true)
            .open(&file_a)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(fixed_time))
            .unwrap();
        let orig_a_mtime = fs::metadata(&file_a).unwrap().modified().unwrap();

        let key_a = catalog::key(&file_a);
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(data_dir.join(format!("{key_a}.json")), r#"{"rating":3}"#).unwrap();

        let entry_a = make_entry(file_a.clone(), "JPEG", false, 1, None, json!({}));
        let entry_b = make_entry(file_b.clone(), "JPEG", false, 1, None, json!({}));
        let all = vec![entry_a.clone(), entry_b.clone()];

        let config = OrganizeConfig {
            action: OrganizeAction::Copy,
            destination: dest_dir.clone(),
            primary: OrganizeAxis::Format,
            secondary: OrganizeAxis::None,
            source_root: src_dir.clone(),
            ..OrganizeConfig::default()
        };
        let plan = plan_items(
            &[
                (&entry_a, catalog::Edit::default()),
                (&entry_b, catalog::Edit::default()),
            ],
            &HashMap::new(),
            &all,
            &HashMap::new(),
            &config,
        );
        let gate = OrganizeConflictGate::new();
        let summary = run_organize_in(&plan, &config, &data_dir, &gate, || false, |_| {}, |_| ());
        assert_eq!(summary.succeeded, 2);

        let copied_a = dest_dir.join("JPEG/A.JPG");
        let copied_b = dest_dir.join("JPEG/B.JPG");
        assert!(file_a.exists() && file_b.exists());
        assert!(copied_a.exists() && copied_b.exists());
        assert_eq!(
            fs::metadata(&copied_a).unwrap().modified().unwrap(),
            orig_a_mtime
        );

        // Edit record copied while keeping original intact.
        assert!(data_dir.join(format!("{key_a}.json")).exists());
        assert!(
            data_dir
                .join(format!("{}.json", catalog::key(&copied_a)))
                .exists()
        );

        // User modifies copied_b after the copy.
        fs::write(&copied_b, b"bbbb-edited").unwrap();

        let record = summary.undo.unwrap();
        let undo_res = undo_organize_in(&record, &data_dir, |_| ());
        assert_eq!(undo_res.restored, 1);
        assert_eq!(undo_res.skipped, 1);
        assert!(!copied_a.exists());
        assert!(copied_b.exists());
        // JPEG dir stays because modified copied_b is still inside.
        assert!(dest_dir.join("JPEG").exists());
    }

    #[test]
    fn collision_policies_rename_skip_and_ask() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        let dest_dir = tmp.path().join("dest");
        let data_dir = tmp.path().join("data");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();

        let existing = dest_dir.join("DUP.JPG");
        fs::write(&existing, b"existing").unwrap();

        let incoming = src_dir.join("DUP.JPG");
        fs::write(&incoming, b"incoming").unwrap();
        let entry = make_entry(incoming.clone(), "JPEG", false, 1, None, json!({}));

        // 1) Skip policy
        let skip_cfg = OrganizeConfig {
            action: OrganizeAction::Copy,
            destination: dest_dir.clone(),
            primary: OrganizeAxis::None,
            secondary: OrganizeAxis::None,
            collision: CollisionPolicy::Skip,
            ..OrganizeConfig::default()
        };
        let plan = plan_items(
            &[(&entry, catalog::Edit::default())],
            &HashMap::new(),
            std::slice::from_ref(&entry),
            &HashMap::new(),
            &skip_cfg,
        );
        let gate = OrganizeConflictGate::new();
        let res_skip =
            run_organize_in(&plan, &skip_cfg, &data_dir, &gate, || false, |_| {}, |_| ());
        assert_eq!(res_skip.skipped, 1);
        assert_eq!(res_skip.succeeded, 0);
        assert_eq!(fs::read(&existing).unwrap(), b"existing");

        // 2) Rename policy
        let rename_cfg = OrganizeConfig {
            collision: CollisionPolicy::Rename,
            ..skip_cfg.clone()
        };
        let res_rename = run_organize_in(
            &plan,
            &rename_cfg,
            &data_dir,
            &gate,
            || false,
            |_| {},
            |_| (),
        );
        assert_eq!(res_rename.succeeded, 1);
        assert_eq!(res_rename.renamed, 1);
        assert_eq!(fs::read(dest_dir.join("DUP-1.JPG")).unwrap(), b"incoming");

        // 3) Ask policy with live response from another thread
        let ask_cfg = OrganizeConfig {
            collision: CollisionPolicy::Ask,
            ..skip_cfg
        };
        let ask_gate = OrganizeConflictGate::new();
        let responder_gate = ask_gate.clone();
        let saw_conflict = Arc::new(AtomicBool::new(false));
        let saw_flag = saw_conflict.clone();

        let res_ask = run_organize_in(
            &plan,
            &ask_cfg,
            &data_dir,
            &ask_gate,
            || false,
            move |ev| {
                if let OrganizeEvent::Conflict(prompt) = ev {
                    saw_flag.store(true, Ordering::SeqCst);
                    assert_eq!(prompt.renamed_name, "DUP-2.JPG");
                    responder_gate.respond(OrganizeConflictReply {
                        action: ConflictReplyAction::Rename,
                        apply_to_all: false,
                    });
                }
            },
            |_| (),
        );
        assert!(saw_conflict.load(Ordering::SeqCst));
        assert_eq!(res_ask.succeeded, 1);
        assert_eq!(res_ask.renamed, 1);
        assert_eq!(fs::read(dest_dir.join("DUP-2.JPG")).unwrap(), b"incoming");
    }

    #[test]
    fn undo_copy_skips_same_size_same_mtime_replacement_and_cleans_copy_records() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        let dest_dir = tmp.path().join("dest");
        let data_dir = tmp.path().join("data");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();
        fs::create_dir_all(&data_dir).unwrap();

        let src_a = src_dir.join("A.JPG");
        let src_b = src_dir.join("B.JPG");
        fs::write(&src_a, b"AAAA1111").unwrap();
        fs::write(&src_b, b"BBBB2222").unwrap();
        fs::write(
            data_dir.join(format!("{}.json", catalog::key(&src_a))),
            r#"{"rating":5,"rejected":false,"rotation":0}"#,
        )
        .unwrap();

        let entry_a = make_entry(src_a.clone(), "JPEG", false, 1, None, json!({}));
        let entry_b = make_entry(src_b.clone(), "JPEG", false, 1, None, json!({}));
        let config = OrganizeConfig {
            action: OrganizeAction::Copy,
            destination: dest_dir.clone(),
            primary: OrganizeAxis::None,
            secondary: OrganizeAxis::None,
            ..OrganizeConfig::default()
        };
        let plan = plan_items(
            &[
                (&entry_a, catalog::Edit::default()),
                (&entry_b, catalog::Edit::default()),
            ],
            &HashMap::new(),
            &[entry_a.clone(), entry_b.clone()],
            &HashMap::new(),
            &config,
        );
        let gate = OrganizeConflictGate::new();
        let summary = run_organize_in(&plan, &config, &data_dir, &gate, || false, |_| {}, |_| ());
        assert_eq!(summary.succeeded, 2);

        let dst_a = dest_dir.join("A.JPG");
        let dst_b = dest_dir.join("B.JPG");
        assert!(
            data_dir
                .join(format!("{}.json", catalog::key(&dst_a)))
                .exists()
        );

        // Replace dst_b with different bytes of the EXACT same length and preserved mtime.
        let orig_mtime = fs::metadata(&dst_b).unwrap().modified().unwrap();
        fs::write(&dst_b, b"XXXX9999").unwrap();
        fs::File::options()
            .write(true)
            .open(&dst_b)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(orig_mtime))
            .unwrap();

        let undo_rec = summary.undo.unwrap();
        let undo_res = undo_organize_in(&undo_rec, &data_dir, |_| ());
        assert_eq!(undo_res.restored, 1);
        assert_eq!(undo_res.skipped, 1);
        assert_eq!(undo_res.remaining_items.len(), 1);
        assert!(!dst_a.exists());
        assert!(
            !data_dir
                .join(format!("{}.json", catalog::key(&dst_a)))
                .exists(),
            "undo copy must clean up copied edit records"
        );
        assert_eq!(
            fs::read(&dst_b).unwrap(),
            b"XXXX9999",
            "replacement file with same size and mtime must not be deleted"
        );
    }

    #[test]
    fn undo_move_skips_unrelated_replacement_at_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        let dest_dir = tmp.path().join("dest");
        let data_dir = tmp.path().join("data");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();
        fs::create_dir_all(&data_dir).unwrap();

        let src = src_dir.join("A.JPG");
        fs::write(&src, b"original-photo-bytes").unwrap();
        fs::write(
            data_dir.join(format!("{}.json", catalog::key(&src))),
            r#"{"rating":4,"rejected":false,"rotation":1}"#,
        )
        .unwrap();

        let entry = make_entry(src.clone(), "JPEG", false, 1, None, json!({}));
        let config = OrganizeConfig {
            action: OrganizeAction::Move,
            destination: dest_dir.clone(),
            primary: OrganizeAxis::None,
            secondary: OrganizeAxis::None,
            ..OrganizeConfig::default()
        };
        let plan = plan_items(
            &[(&entry, catalog::Edit::default())],
            &HashMap::new(),
            std::slice::from_ref(&entry),
            &HashMap::new(),
            &config,
        );
        let gate = OrganizeConflictGate::new();
        let summary = run_organize_in(&plan, &config, &data_dir, &gate, || false, |_| {}, |_| ());
        let dst = dest_dir.join("A.JPG");
        assert!(dst.exists());

        // User moves original away in Finder and places an unrelated A.JPG at destination.
        let elsewhere = dest_dir.join("A-renamed.JPG");
        fs::rename(&dst, &elsewhere).unwrap();
        fs::write(&dst, b"unrelated-new-photo!").unwrap();

        let undo_res = undo_organize_in(&summary.undo.unwrap(), &data_dir, |_| ());
        assert_eq!(undo_res.restored, 0);
        assert_eq!(undo_res.skipped, 1);
        assert_eq!(undo_res.remaining_items.len(), 1);
        assert!(
            !src.exists(),
            "unrelated replacement must not be moved to source"
        );
        assert_eq!(fs::read(&dst).unwrap(), b"unrelated-new-photo!");
    }

    #[test]
    fn moving_into_previously_occupied_path_replaces_or_clears_stale_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        fs::create_dir_all(&data_dir).unwrap();

        let src1 = tmp.path().join("s1.jpg");
        let src2 = tmp.path().join("s2.jpg");
        let dst = tmp.path().join("dest.jpg");

        // Stale 5-star record already exists for dst
        let dst_edit = data_dir.join(format!("{}.json", catalog::key(&dst)));
        fs::write(&dst_edit, r#"{"rating":5,"rejected":false,"rotation":0}"#).unwrap();

        // Moving an edited photo (2 stars) replaces the stale 5-star record
        let src1_edit = data_dir.join(format!("{}.json", catalog::key(&src1)));
        fs::write(&src1_edit, r#"{"rating":2,"rejected":false,"rotation":1}"#).unwrap();
        migrate_ibis_records_in(&data_dir, &src1, &dst, false);
        assert!(!src1_edit.exists());
        assert!(
            fs::read_to_string(&dst_edit)
                .unwrap()
                .contains("\"rating\":2")
        );

        // Moving an unedited photo into dst clears the stale record instead of inheriting 2 stars
        migrate_ibis_records_in(&data_dir, &src2, &dst, false);
        assert!(!dst_edit.exists());
    }

    #[test]
    fn paired_conflict_resolution_keeps_raw_and_jpeg_together() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        let dest_dir = tmp.path().join("dest");
        let data_dir = tmp.path().join("data");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();
        fs::create_dir_all(&data_dir).unwrap();

        let jpg_src = src_dir.join("IMG.JPG");
        let raw_src = src_dir.join("IMG.CR3");
        fs::write(&jpg_src, b"new-jpg").unwrap();
        fs::write(&raw_src, b"new-raw").unwrap();
        // Pre-existing IMG.JPG only (IMG.CR3 is free!)
        fs::write(dest_dir.join("IMG.JPG"), b"old-jpg").unwrap();

        let jpg = make_entry(jpg_src.clone(), "JPEG", false, 1, None, json!({}));
        let raw = make_entry(raw_src.clone(), "CR3", false, 1, None, json!({}));
        let mut pairs = HashMap::new();
        pairs.insert(jpg_src.clone(), raw_src.clone());
        pairs.insert(raw_src.clone(), jpg_src.clone());

        // 1) Skip skips BOTH members of the pair
        let skip_cfg = OrganizeConfig {
            action: OrganizeAction::Copy,
            destination: dest_dir.clone(),
            primary: OrganizeAxis::None,
            secondary: OrganizeAxis::None,
            include_pairs: true,
            collision: CollisionPolicy::Skip,
            ..OrganizeConfig::default()
        };
        let plan = plan_items(
            &[(&jpg, catalog::Edit::default())],
            &pairs,
            &[jpg.clone(), raw.clone()],
            &HashMap::new(),
            &skip_cfg,
        );
        let gate = OrganizeConflictGate::new();
        let skip_res =
            run_organize_in(&plan, &skip_cfg, &data_dir, &gate, || false, |_| {}, |_| ());
        assert_eq!(skip_res.skipped, 2);
        assert!(!dest_dir.join("IMG.CR3").exists());

        // 2) Rename renames BOTH to IMG-1.JPG and IMG-1.CR3
        let rename_cfg = OrganizeConfig {
            collision: CollisionPolicy::Rename,
            ..skip_cfg
        };
        let rename_res = run_organize_in(
            &plan,
            &rename_cfg,
            &data_dir,
            &gate,
            || false,
            |_| {},
            |_| (),
        );
        assert_eq!(rename_res.succeeded, 2);
        assert_eq!(rename_res.renamed, 2);
        assert!(dest_dir.join("IMG-1.JPG").exists());
        assert!(dest_dir.join("IMG-1.CR3").exists());
        assert!(!dest_dir.join("IMG.CR3").exists());
        assert_eq!(fs::read(dest_dir.join("IMG.JPG")).unwrap(), b"old-jpg");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn cross_volume_move_preserves_macos_extended_attributes() {
        use super::transfer::move_file_cross_volume_no_clobber;
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("tagged.jpg");
        let dst = tmp.path().join("moved.jpg");
        fs::write(&src, b"photo-with-xattr").unwrap();

        let attr = CString::new("user.ibis.test").unwrap();
        let val = b"blue-tag";
        let c_src = CString::new(src.as_os_str().as_bytes()).unwrap();
        let rc = unsafe {
            libc::setxattr(
                c_src.as_ptr(),
                attr.as_ptr(),
                val.as_ptr() as *const libc::c_void,
                val.len(),
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        assert_eq!(rc, 0);

        match move_file_cross_volume_no_clobber(&src, &dst).unwrap() {
            TransferOutcome::Done { .. } => {}
            TransferOutcome::AlreadyExists => panic!("unexpected collision"),
        }
        assert!(!src.exists());
        assert!(dst.exists());

        let c_dst = CString::new(dst.as_os_str().as_bytes()).unwrap();
        let mut buf = [0u8; 32];
        let got = unsafe {
            libc::getxattr(
                c_dst.as_ptr(),
                attr.as_ptr(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        assert_eq!(got as usize, val.len());
        assert_eq!(&buf[..val.len()], val);
    }
}
