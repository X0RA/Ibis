//! Reusable GIO mounting, enumeration, original-file preview transfers, and batch import.
pub mod previews;

use super::{camera, iphone};
use crate::devices::{
    ConflictGate, DeviceLocator, ImportSummary, Item, Message, SubfolderMode, Visibility,
    cache::{self, format_date_from_unix, is_photo_ext, is_video_ext, preserve_modified},
    transfer::{CopyError, import_batch},
};
use gio::{Cancellable, File, FileQueryInfoFlags, FileType, glib, prelude::*};
use std::{
    cell::RefCell,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

pub use crate::devices::cache::IoResult;
const ATTRS: &str =
    "standard::name,standard::type,standard::size,standard::content-type,time::modified";

pub fn check_cancelled(cancel: &Cancellable) -> IoResult<()> {
    if cancel.is_cancelled() {
        Err(glib::Error::new(gio::IOErrorEnum::Cancelled, "Canceled").into())
    } else {
        Ok(())
    }
}

fn media_root(root: File) -> File {
    if root.uri().starts_with("afc://") {
        root.child("DCIM")
    } else {
        root
    }
}

pub fn resolve_volume(device: &DeviceLocator, cancel: &Cancellable) -> IoResult<File> {
    let mut volumes = gio::VolumeMonitor::get().volumes();
    volumes.sort_by_key(|volume| {
        !volume
            .activation_root()
            .is_some_and(|root| root.uri().starts_with("afc://"))
    });
    for volume in volumes {
        check_cancelled(cancel)?;
        let unix = volume.identifier("unix-device").unwrap_or_default();
        let activation = volume.activation_root();
        let uri = activation
            .as_ref()
            .map(|file| file.uri().to_string())
            .unwrap_or_default();
        let device_match =
            iphone::matches_uri(&uri, &device.serial) || camera::matches_uri(&uri, &device.serial);
        if uri.starts_with("afc://") && !iphone::matches_uri(&uri, &device.serial) {
            continue;
        }
        let block_match = !device.sysfs.is_empty()
            && unix.starts_with("/dev/")
            && Path::new(unix.as_str()).file_name().is_some_and(|name| {
                fs::canonicalize(Path::new("/sys/class/block").join(name))
                    .is_ok_and(|path| path.starts_with(&device.sysfs))
            });
        if unix.as_str() != device.usb && !device_match && !block_match {
            continue;
        }
        if let Some(mount) = volume.get_mount() {
            return Ok(media_root(mount.root()));
        }

        let context = glib::MainContext::ref_thread_default();
        let main_loop = glib::MainLoop::new(Some(&context), false);
        let result = Rc::new(RefCell::new(None));
        let callback_result = result.clone();
        let callback_loop = main_loop.clone();
        volume.mount(
            gio::MountMountFlags::NONE,
            Some(&gio::MountOperation::new()),
            Some(cancel),
            move |value| {
                *callback_result.borrow_mut() = Some(value);
                callback_loop.quit();
            },
        );
        main_loop.run();
        let mount_result = result
            .borrow_mut()
            .take()
            .ok_or("Device mount did not complete")?;
        if let Err(error) = mount_result
            && !error.matches(gio::IOErrorEnum::AlreadyMounted)
        {
            return Err(error.into());
        }
        check_cancelled(cancel)?;
        if let Some(mount) = volume.get_mount() {
            return Ok(media_root(mount.root()));
        }
        if let Some(root) = activation {
            return Ok(media_root(root));
        }
    }
    Err("Device is unavailable. Reconnect it, unlock it, and allow photo access. Camera access requires gvfs-gphoto2; iPhone access may also require gvfs-afc.".into())
}

pub fn list_media(root: &File, cancel: &Cancellable, emit: &impl Fn(Message)) -> IoResult<usize> {
    let mut pending = vec![root.clone()];
    let mut batch = Vec::new();
    let mut count = 0;
    let mut folders = 0;
    let mut errors = Vec::new();
    let mut last_update = Instant::now();
    while let Some(folder) = pending.pop() {
        check_cancelled(cancel)?;
        let folder_name = folder
            .basename()
            .unwrap_or_else(|| PathBuf::from("Device"))
            .to_string_lossy()
            .into_owned();
        emit(Message::ScanProgress {
            count,
            folders,
            folder: folder_name.clone(),
        });
        let result: IoResult<()> = (|| {
            let enumerator = folder.enumerate_children(
                ATTRS,
                FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                Some(cancel),
            )?;
            let scan_result: IoResult<()> = (|| {
                while let Some(info) = enumerator.next_file(Some(cancel))? {
                    check_cancelled(cancel)?;
                    let name_path = info.name();
                    let name = name_path.to_string_lossy().into_owned();
                    if name.starts_with('.') {
                        continue;
                    }
                    let child = folder.child(&name_path);
                    if info.file_type() == FileType::Directory {
                        pending.push(child);
                        continue;
                    }
                    if info.file_type() != FileType::Regular {
                        continue;
                    }
                    let extension = name_path
                        .extension()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_ascii_lowercase();
                    let mime = info
                        .attribute_string("standard::content-type")
                        .unwrap_or_default();
                    let video = is_video_ext(&extension) || mime.starts_with("video/");
                    if !video && !is_photo_ext(&extension) && !mime.starts_with("image/") {
                        continue;
                    }
                    let modified = info.attribute_uint64("time::modified");
                    let date = format_date_from_unix(modified);
                    batch.push(Item {
                        metadata: Default::default(),
                        visibility: Visibility::Normal,
                        uri: child.uri().to_string(),
                        name,
                        video,
                        size: info.size().max(0) as u64,
                        modified,
                        date,
                    });
                    count += 1;
                    if last_update.elapsed() >= Duration::from_millis(250) {
                        emit(Message::ScanProgress {
                            count,
                            folders,
                            folder: folder_name.clone(),
                        });
                        last_update = Instant::now();
                    }
                    if batch.len() >= 100 {
                        emit(Message::Items(std::mem::take(&mut batch)));
                    }
                }
                Ok(())
            })();
            let _ = enumerator.close(gio::Cancellable::NONE);
            scan_result
        })();
        check_cancelled(cancel)?;
        if let Err(error) = result {
            errors.push(error.to_string());
        }
        folders += 1;
        emit(Message::ScanProgress {
            count,
            folders,
            folder: folder_name,
        });
    }
    if !batch.is_empty() {
        emit(Message::Items(batch));
    }
    if let Some(error) = errors.first() {
        if count == 0 {
            return Err(format!("Could not read device photos: {error}").into());
        }
        emit(Message::Warning(format!(
            "{} folder(s) could not be read: {error}",
            errors.len()
        )));
    }
    emit(Message::Done);
    Ok(count)
}

pub fn prepare_original(
    item: &Item,
    cache_dir: &Path,
    cancel: &Cancellable,
    emit: &impl Fn(Message),
) -> IoResult<PathBuf> {
    check_cancelled(cancel)?;
    let directory = cache_dir.join(cache::key(item));
    fs::create_dir_all(&directory)?;
    let name = Path::new(&item.name)
        .file_name()
        .ok_or("Invalid filename")?;
    let target = directory.join(name);
    if fs::metadata(&target).is_ok_and(|metadata| metadata.is_file() && metadata.len() == item.size)
    {
        emit(Message::Progress {
            current: item.size,
            total: item.size,
        });
        return Ok(target);
    }
    let partial = cache::PartialFile::new(&target);
    let mut last_update = Instant::now();
    emit(Message::Progress {
        current: 0,
        total: item.size,
    });
    File::for_uri(&item.uri).copy(
        &File::for_path(&partial.0),
        gio::FileCopyFlags::OVERWRITE,
        Some(cancel),
        Some(&mut |current, total| {
            if last_update.elapsed() >= Duration::from_millis(100)
                || (total > 0 && current >= total)
            {
                last_update = Instant::now();
                emit(Message::Progress {
                    current: current.max(0) as u64,
                    total: total.max(0) as u64,
                });
            }
        }),
    )?;
    check_cancelled(cancel)?;
    preserve_modified(&partial.0, item.modified);
    fs::rename(&partial.0, &target)?;
    Ok(target)
}

/// Copies a batch of device items into `destination`, optionally organized into date subfolders.
/// Prompts via `conflict_gate` on filename conflicts with per-file Rename / Skip + Apply-to-all.
pub fn import_items(
    items: &[Item],
    destination: &Path,
    subfolders: SubfolderMode,
    conflict_gate: &ConflictGate,
    cancel: &Cancellable,
    emit: &impl Fn(Message),
) -> ImportSummary {
    import_batch(
        items,
        destination,
        subfolders,
        conflict_gate,
        || cancel.is_cancelled(),
        emit,
        |item, partial, on_progress| {
            File::for_uri(&item.uri)
                .copy(
                    &File::for_path(partial),
                    gio::FileCopyFlags::OVERWRITE,
                    Some(cancel),
                    Some(&mut |current, total| {
                        on_progress(current.max(0) as u64, total.max(0) as u64);
                    }),
                )
                .map_err(|error| {
                    if error.matches(gio::IOErrorEnum::Cancelled) {
                        CopyError::Cancelled
                    } else {
                        CopyError::Failed(error.to_string())
                    }
                })
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::{ConflictAction, ConflictReply};
    use std::{os::unix::fs::symlink, time::UNIX_EPOCH};

    fn local_item(path: &Path, date: &str, modified: u64) -> Item {
        Item {
            metadata: Default::default(),
            visibility: Visibility::Normal,
            uri: File::for_path(path).uri().to_string(),
            name: path.file_name().unwrap().to_string_lossy().into_owned(),
            video: path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mov")),
            size: fs::metadata(path).unwrap().len(),
            modified,
            date: date.into(),
        }
    }

    #[test]
    fn native_listing_is_recursive_and_reports_real_progress() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("DCIM")).unwrap();
        fs::write(dir.path().join("DCIM/a.JPG"), b"metadata only").unwrap();
        fs::write(dir.path().join("DCIM/b.MOV"), b"video").unwrap();
        fs::create_dir(dir.path().join("DCIM/202609__")).unwrap();
        fs::write(dir.path().join("DCIM/202609__/IMG_0001.HEIC"), b"photo").unwrap();
        fs::write(dir.path().join("notes.txt"), b"ignore").unwrap();
        symlink(dir.path(), dir.path().join("loop")).unwrap();
        let messages = RefCell::new(Vec::new());
        list_media(
            &File::for_path(dir.path()),
            &Cancellable::new(),
            &|message| messages.borrow_mut().push(message),
        )
        .unwrap();
        let messages = messages.into_inner();
        let items: Vec<_> = messages
            .iter()
            .filter_map(|message| {
                if let Message::Items(items) = message {
                    Some(items)
                } else {
                    None
                }
            })
            .flatten()
            .collect();
        assert_eq!(items.len(), 3);
        assert!(
            items
                .iter()
                .any(|item| item.name == "IMG_0001.HEIC" && !item.video)
        );
        assert!(items.iter().any(|item| item.name == "b.MOV" && item.video));
        assert!(messages.iter().any(|message| matches!(
            message,
            Message::ScanProgress {
                count: 3,
                folders: 3,
                ..
            }
        )));
        assert!(matches!(messages.last(), Some(Message::Done)));
    }

    #[test]
    fn original_copy_reports_bytes_and_keeps_format_and_cache() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("sample.MOV");
        let contents = vec![42; 1024 * 1024];
        fs::write(&source, &contents).unwrap();
        let mut item = local_item(&source, "2026-09-16", 1_700_000_000);
        item.name = "../../sample.MOV".into();
        let messages = RefCell::new(Vec::new());
        let target = prepare_original(&item, dir.path(), &Cancellable::new(), &|message| {
            messages.borrow_mut().push(message)
        })
        .unwrap();
        assert!(target.starts_with(dir.path()));
        assert_eq!(target.extension().unwrap(), "MOV");
        assert_eq!(fs::read(&target).unwrap(), contents);
        assert!(messages.borrow().iter().any(|message| matches!(
            message,
            Message::Progress { current, total } if *current == 1024 * 1024 && *total == *current
        )));
        fs::remove_file(source).unwrap();
        assert_eq!(
            prepare_original(&item, dir.path(), &Cancellable::new(), &|_| {}).unwrap(),
            target
        );
    }

    #[test]
    fn cancellation_cleans_partial_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("large.MOV");
        fs::write(&source, vec![0; 2 * 1024 * 1024]).unwrap();
        let item = local_item(&source, "2026-09-16", 1);
        let cancel = Cancellable::new();
        let result = prepare_original(&item, dir.path(), &cancel, &|message| {
            if matches!(message, Message::Progress { current, .. } if current > 0) {
                cancel.cancel();
            }
        });
        assert!(result.is_err());
        assert_eq!(
            fs::read_dir(dir.path().join(cache::key(&item)))
                .unwrap()
                .count(),
            0
        );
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

        // Pre-populate conflicting files in destination/2026/09/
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

        let summary = import_items(
            &items,
            dst.path(),
            SubfolderMode::YearMonth,
            &gate,
            &Cancellable::new(),
            &|msg| {
                if let Message::ImportConflict(_) = msg {
                    let n = prompt_count.get();
                    prompt_count.set(n + 1);
                    if n == 0 {
                        // First conflict: skip just this one
                        gate_for_cb.respond(ConflictReply {
                            action: ConflictAction::Skip,
                            apply_to_all: false,
                        });
                    } else {
                        // Second conflict: rename AND apply to all remaining
                        gate_for_cb.respond(ConflictReply {
                            action: ConflictAction::Rename,
                            apply_to_all: true,
                        });
                    }
                }
            },
        );

        // Prompted only twice (3rd conflict used remembered Rename)
        assert_eq!(prompt_count.get(), 2);
        assert_eq!(summary.copied, 2);
        assert_eq!(summary.renamed, 2);
        assert_eq!(summary.skipped, 2); // IMG_0001 skipped + SECRET withheld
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

        // Modified timestamp preserved
        let mtime = fs::metadata(existing_dir.join("IMG_0002 (1).JPG"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_eq!(mtime, 1_700_000_000);
    }
}
