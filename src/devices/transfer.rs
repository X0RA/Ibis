//! Shared batch import orchestrator with date subfolders, conflict gating, and atomic writes.
use crate::devices::{
    ConflictAction, ConflictGate, ConflictPrompt, ImportSummary, Item, Message, SubfolderMode,
    Visibility,
    cache::{PartialFile, preserve_modified},
    unique_target_path,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind},
    path::Path,
    time::{Duration, Instant},
};

pub enum CopyError {
    Cancelled,
    Failed(String),
}

/// Publishes `partial` at `target` without ever overwriting an existing destination file.
/// Uses atomic `hard_link` + unlink on POSIX filesystems, with an `O_CREAT | O_EXCL` copy
/// fallback for filesystems (e.g. FAT32/exFAT) that do not support hard links.
fn finalize_no_clobber(partial: &Path, target: &Path, modified_secs: u64) -> io::Result<()> {
    match fs::hard_link(partial, target) {
        Ok(()) => {
            let _ = fs::remove_file(partial);
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Err(error),
        Err(error) if hard_link_unsupported(&error) => {
            let mut input = File::open(partial)?;
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(target)?;
            if let Err(copy_err) = io::copy(&mut input, &mut output).and_then(|_| output.sync_all())
            {
                drop(output);
                let _ = fs::remove_file(target);
                return Err(copy_err);
            }
            drop(output);
            preserve_modified(target, modified_secs);
            let _ = fs::remove_file(partial);
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn hard_link_unsupported(error: &io::Error) -> bool {
    if error.kind() == ErrorKind::Unsupported {
        return true;
    }
    matches!(
        error.raw_os_error(),
        Some(libc::EOPNOTSUPP | libc::EPERM | libc::EXDEV | libc::ENOSYS)
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_conflict(
    safe_name: &str,
    target_dir: &Path,
    target: &Path,
    incoming_size: u64,
    remaining_count: usize,
    remembered: &mut Option<ConflictAction>,
    conflict_gate: &ConflictGate,
    is_cancelled: &impl Fn() -> bool,
    emit: &impl Fn(Message),
) -> Option<ConflictAction> {
    if let Some(action) = *remembered {
        return Some(action);
    }
    let renamed_path = unique_target_path(target_dir, safe_name);
    let renamed_name = renamed_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| safe_name.to_owned());
    let existing_size = fs::metadata(target).map_or(0, |m| m.len());
    emit(Message::ImportConflict(ConflictPrompt {
        file_name: safe_name.to_owned(),
        target_path: target.to_string_lossy().into_owned(),
        renamed_name,
        existing_size,
        incoming_size,
        remaining_count,
    }));
    let reply = conflict_gate.wait(is_cancelled)?;
    if reply.apply_to_all {
        *remembered = Some(reply.action);
    }
    Some(reply.action)
}

/// Copies a batch of device items into `destination`, optionally organized into date subfolders.
/// Prompts via `conflict_gate` on filename conflicts with per-file Rename / Skip + Apply-to-all.
#[allow(clippy::too_many_arguments)]
pub fn import_batch(
    items: &[Item],
    destination: &Path,
    subfolders: SubfolderMode,
    conflict_gate: &ConflictGate,
    is_cancelled: impl Fn() -> bool,
    emit: &impl Fn(Message),
    mut copy_item: impl FnMut(&Item, &Path, &mut dyn FnMut(u64, u64)) -> Result<(), CopyError>,
) -> ImportSummary {
    let mut summary = ImportSummary {
        destination: destination.to_path_buf(),
        ..Default::default()
    };
    let total_files = items.len();
    let mut remembered: Option<ConflictAction> = None;

    for (index, item) in items.iter().enumerate() {
        if is_cancelled() {
            summary.cancelled = true;
            break;
        }
        if item.visibility == Visibility::Unknown {
            summary.skipped += 1;
            continue;
        }
        let Some(safe_name_os) = Path::new(&item.name).file_name() else {
            summary.failed += 1;
            summary
                .first_error
                .get_or_insert_with(|| format!("Invalid filename: {}", item.name));
            continue;
        };
        let safe_name = safe_name_os.to_string_lossy().into_owned();
        let rel = subfolders.relative_dir(&item.date);
        let target_dir = if rel.as_os_str().is_empty() {
            destination.to_path_buf()
        } else {
            destination.join(rel)
        };
        if let Err(error) = fs::create_dir_all(&target_dir) {
            summary.failed += 1;
            summary
                .first_error
                .get_or_insert_with(|| format!("Could not create folder: {error}"));
            continue;
        }

        let remaining_count = total_files.saturating_sub(index + 1);
        let mut target = target_dir.join(&safe_name);
        let mut was_renamed = false;
        if target.exists() {
            let Some(action) = resolve_conflict(
                &safe_name,
                &target_dir,
                &target,
                item.size,
                remaining_count,
                &mut remembered,
                conflict_gate,
                &is_cancelled,
                emit,
            ) else {
                summary.cancelled = true;
                break;
            };
            match action {
                ConflictAction::Skip => {
                    summary.skipped += 1;
                    continue;
                }
                ConflictAction::Rename => {
                    target = unique_target_path(&target_dir, &safe_name);
                    was_renamed = true;
                }
            }
        }

        let display_name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| safe_name.clone());
        emit(Message::ImportProgress {
            index: index + 1,
            total_files,
            file_name: display_name.clone(),
            file_current: 0,
            file_total: item.size,
        });

        let partial = PartialFile::new(&target);
        let mut last_update = Instant::now();
        let mut on_progress = |current: u64, total: u64| {
            if last_update.elapsed() >= Duration::from_millis(100)
                || (total > 0 && current >= total)
            {
                last_update = Instant::now();
                emit(Message::ImportProgress {
                    index: index + 1,
                    total_files,
                    file_name: display_name.clone(),
                    file_current: current,
                    file_total: total,
                });
            }
        };

        let copy_result = copy_item(item, &partial.0, &mut on_progress);

        if is_cancelled() {
            summary.cancelled = true;
            break;
        }

        match copy_result {
            Ok(()) => {
                preserve_modified(&partial.0, item.modified);
                loop {
                    match finalize_no_clobber(&partial.0, &target, item.modified) {
                        Ok(()) => {
                            summary.copied += 1;
                            if was_renamed {
                                summary.renamed += 1;
                            }
                            break;
                        }
                        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                            if was_renamed {
                                target = unique_target_path(&target_dir, &safe_name);
                                continue;
                            }
                            let Some(action) = resolve_conflict(
                                &safe_name,
                                &target_dir,
                                &target,
                                item.size,
                                remaining_count,
                                &mut remembered,
                                conflict_gate,
                                &is_cancelled,
                                emit,
                            ) else {
                                summary.cancelled = true;
                                break;
                            };
                            match action {
                                ConflictAction::Skip => {
                                    summary.skipped += 1;
                                    break;
                                }
                                ConflictAction::Rename => {
                                    target = unique_target_path(&target_dir, &safe_name);
                                    was_renamed = true;
                                }
                            }
                        }
                        Err(error) => {
                            summary.failed += 1;
                            summary
                                .first_error
                                .get_or_insert_with(|| format!("{safe_name}: {error}"));
                            break;
                        }
                    }
                }
                if summary.cancelled {
                    break;
                }
            }
            Err(CopyError::Cancelled) => {
                summary.cancelled = true;
                break;
            }
            Err(CopyError::Failed(error)) => {
                summary.failed += 1;
                summary
                    .first_error
                    .get_or_insert_with(|| format!("{safe_name}: {error}"));
            }
        }
    }

    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::ConflictReply;
    use std::time::UNIX_EPOCH;

    fn local_item(path: &Path, date: &str, modified: u64) -> Item {
        Item {
            metadata: Default::default(),
            visibility: Visibility::Normal,
            uri: path.to_string_lossy().into_owned(),
            name: path.file_name().unwrap().to_string_lossy().into_owned(),
            video: false,
            size: fs::metadata(path).unwrap().len(),
            modified,
            date: date.into(),
        }
    }

    #[test]
    fn batch_import_organizes_subfolders_handles_conflicts_and_withholds_unknown() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let f1 = src.path().join("IMG_0001.JPG");
        let f2 = src.path().join("IMG_0002.JPG");
        let f3 = src.path().join("IMG_0003.JPG");
        let unknown_file = src.path().join("SECRET.JPG");
        fs::write(&f1, b"new-one").unwrap();
        fs::write(&f2, b"new-two").unwrap();
        fs::write(&f3, b"new-three").unwrap();
        fs::write(&unknown_file, b"do-not-copy").unwrap();

        let existing_dir = dst.path().join("2026/09");
        fs::create_dir_all(&existing_dir).unwrap();
        fs::write(existing_dir.join("IMG_0001.JPG"), b"old-one").unwrap();
        fs::write(existing_dir.join("IMG_0002.JPG"), b"old-two").unwrap();
        fs::write(existing_dir.join("IMG_0003.JPG"), b"old-three").unwrap();

        let mut unknown = local_item(&unknown_file, "2026-09-16", 1_700_000_000);
        unknown.visibility = Visibility::Unknown;
        let items = vec![
            local_item(&f1, "2026-09-16", 1_700_000_000),
            local_item(&f2, "2026-09-16", 1_700_000_000),
            local_item(&f3, "2026-09-16", 1_700_000_000),
            unknown,
        ];

        let gate = ConflictGate::new();
        let gate_for_cb = gate.clone();
        let prompt_count = std::cell::Cell::new(0usize);

        let summary = import_batch(
            &items,
            dst.path(),
            SubfolderMode::YearMonth,
            &gate,
            || false,
            &|msg| {
                if let Message::ImportConflict(_) = msg {
                    let n = prompt_count.get();
                    prompt_count.set(n + 1);
                    if n == 0 {
                        gate_for_cb.respond(ConflictReply {
                            action: ConflictAction::Skip,
                            apply_to_all: false,
                        });
                    } else {
                        gate_for_cb.respond(ConflictReply {
                            action: ConflictAction::Rename,
                            apply_to_all: true,
                        });
                    }
                }
            },
            |item, partial, progress| {
                fs::copy(&item.uri, partial).map_err(|e| CopyError::Failed(e.to_string()))?;
                progress(item.size, item.size);
                Ok(())
            },
        );

        assert_eq!(prompt_count.get(), 2);
        assert_eq!(summary.copied, 2);
        assert_eq!(summary.renamed, 2);
        assert_eq!(summary.skipped, 2);
        assert_eq!(summary.failed, 0);
        assert!(!summary.cancelled);

        assert_eq!(
            fs::read(existing_dir.join("IMG_0001.JPG")).unwrap(),
            b"old-one"
        );
        assert!(!existing_dir.join("IMG_0001 (1).JPG").exists());
        assert_eq!(
            fs::read(existing_dir.join("IMG_0002.JPG")).unwrap(),
            b"old-two"
        );
        assert_eq!(
            fs::read(existing_dir.join("IMG_0002 (1).JPG")).unwrap(),
            b"new-two"
        );
        assert_eq!(
            fs::read(existing_dir.join("IMG_0003 (1).JPG")).unwrap(),
            b"new-three"
        );
        assert!(!existing_dir.join("SECRET.JPG").exists());

        let mtime = fs::metadata(existing_dir.join("IMG_0002 (1).JPG"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_eq!(mtime, 1_700_000_000);
    }

    #[test]
    fn concurrent_destination_creation_during_copy_triggers_conflict_policy_without_overwrite() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let f1 = src.path().join("RACE.JPG");
        fs::write(&f1, b"incoming-copy").unwrap();
        let items = vec![local_item(&f1, "2026-09-16", 1_700_000_000)];

        let gate = ConflictGate::new();
        let gate_for_cb = gate.clone();
        let prompts = std::cell::Cell::new(0usize);
        let dst_file = dst.path().join("RACE.JPG");

        let summary = import_batch(
            &items,
            dst.path(),
            SubfolderMode::Flat,
            &gate,
            || false,
            &|msg| {
                if let Message::ImportConflict(_) = msg {
                    prompts.set(prompts.get() + 1);
                    gate_for_cb.respond(ConflictReply {
                        action: ConflictAction::Rename,
                        apply_to_all: false,
                    });
                }
            },
            |item, partial, progress| {
                // Simulate another process creating the destination file while the copy is in flight.
                fs::write(&dst_file, b"concurrent-existing").unwrap();
                fs::copy(&item.uri, partial).map_err(|e| CopyError::Failed(e.to_string()))?;
                progress(item.size, item.size);
                Ok(())
            },
        );

        assert_eq!(prompts.get(), 1);
        assert_eq!(summary.copied, 1);
        assert_eq!(summary.renamed, 1);
        assert_eq!(summary.failed, 0);
        assert_eq!(fs::read(&dst_file).unwrap(), b"concurrent-existing");
        assert_eq!(
            fs::read(dst.path().join("RACE (1).JPG")).unwrap(),
            b"incoming-copy"
        );
    }
}
