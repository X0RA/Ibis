//! macOS iPhone/iPad AFC backend via libimobiledevice over Apple's native /var/run/usbmuxd,
//! with full Photos.sqlite Hidden-gallery privacy parity via shared `iphone_db`.
mod afc;

pub use afc::{AfcSession, discover};

use super::save_preview_bytes;
use crate::devices::{
    Item, Message,
    cache::{
        IoResult, PartialFile, format_date_from_unix, is_photo_ext, is_video_ext, key,
        preserve_modified,
    },
    iphone_db::IphoneIndex,
    transfer::CopyError,
};
use afc::StatOutcome;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const MAX_PREVIEW_BYTES: usize = 16 * 1024 * 1024;

pub fn make_uri(udid: &str, afc_path: &str) -> String {
    let normalized = if afc_path.starts_with('/') {
        afc_path.to_owned()
    } else {
        format!("/{afc_path}")
    };
    format!("afc://{udid}{normalized}")
}

pub fn parse_uri(uri: &str) -> Option<(&str, &str)> {
    let rest = uri.strip_prefix("afc://")?;
    let slash = rest.find('/')?;
    let udid = &rest[..slash];
    let path = &rest[slash..];
    if udid.is_empty() || path.len() <= 1 {
        return None;
    }
    Some((udid, path))
}

pub fn thumbnail_candidates(afc_path: &str) -> Vec<String> {
    let Some(rel) = afc_path.strip_prefix("/DCIM/") else {
        return Vec::new();
    };
    if rel.is_empty() {
        return Vec::new();
    }
    let base = format!("/PhotoData/Thumbnails/V2/DCIM/{rel}");
    ["5005.JPG", "5003.JPG", "5005.jpg", "5003.jpg"]
        .iter()
        .map(|name| format!("{base}/{name}"))
        .collect()
}

/// Ensures our private local temporary snapshot of `Photos.sqlite` replays any copied `-wal`
/// or `-journal` before `IphoneIndex::read_sqlite` opens it with `SQLITE_OPEN_READ_ONLY`.
/// Never touches any file on the iPhone itself.
fn prepare_local_snapshot(local_db: &Path) -> IoResult<()> {
    let conn = rusqlite::Connection::open(local_db)?;
    conn.busy_timeout(Duration::from_secs(2))?;
    let _ = conn.pragma_query(None, "wal_checkpoint", |_| Ok(()));
    Ok(())
}

const SNAPSHOT_ATTEMPTS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    mtime_ns: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DbGeneration {
    main: FileStamp,
    wal: Option<FileStamp>,
    journal: Option<FileStamp>,
}

trait AfcSnapshotSource {
    fn stat_file(&self, path: &str) -> IoResult<StatOutcome>;
    fn copy_file(
        &self,
        remote: &str,
        dest: &Path,
        expected_size: u64,
        cancel: &AtomicBool,
    ) -> Result<(), CopyError>;
}

impl AfcSnapshotSource for AfcSession {
    fn stat_file(&self, path: &str) -> IoResult<StatOutcome> {
        self.stat(path)
    }

    fn copy_file(
        &self,
        remote: &str,
        dest: &Path,
        expected_size: u64,
        cancel: &AtomicBool,
    ) -> Result<(), CopyError> {
        self.copy_to_file(remote, dest, expected_size, cancel, &mut |_, _| {})
    }
}

fn probe_sidecar(src: &impl AfcSnapshotSource, remote: &str) -> IoResult<Option<FileStamp>> {
    match src.stat_file(remote)? {
        StatOutcome::NotFound => Ok(None),
        StatOutcome::Found(st) if st.is_reg != 0 => Ok(Some(FileStamp {
            size: st.size,
            mtime_ns: st.mtime_ns,
        })),
        StatOutcome::Found(_) => Err(format!(
            "Unexpected non-file metadata entry at {remote}. No media has been displayed."
        )
        .into()),
    }
}

fn probe_generation(src: &impl AfcSnapshotSource) -> IoResult<DbGeneration> {
    let main = match src.stat_file("/PhotoData/Photos.sqlite")? {
        StatOutcome::Found(st) if st.is_reg != 0 && st.size > 0 => FileStamp {
            size: st.size,
            mtime_ns: st.mtime_ns,
        },
        StatOutcome::Found(_) | StatOutcome::NotFound => {
            return Err(
                "Cannot read iPhone hidden-status metadata (Photos.sqlite missing or invalid). No media has been displayed. Return to Devices and try again."
                    .into(),
            );
        }
    };
    let wal = probe_sidecar(src, "/PhotoData/Photos.sqlite-wal")?;
    let journal = probe_sidecar(src, "/PhotoData/Photos.sqlite-journal")?;
    Ok(DbGeneration { main, wal, journal })
}

fn snapshot_database(
    src: &impl AfcSnapshotSource,
    cache_dir: &Path,
    cancel: &Arc<AtomicBool>,
) -> IoResult<IphoneIndex> {
    for attempt in 0..SNAPSHOT_ATTEMPTS {
        if cancel.load(Ordering::Relaxed) {
            return Err("Canceled".into());
        }
        let temp_dir = tempfile::tempdir_in(cache_dir)?;
        let local_db = temp_dir.path().join("Photos.sqlite");

        let before = probe_generation(src)?;
        let copy_one = |remote: &str, dest: &Path, expected: u64| -> Result<(), CopyError> {
            src.copy_file(remote, dest, expected, cancel)
        };

        // Copy main Photos.sqlite and any active WAL/journal at their probed sizes.
        let mut copy_err: Option<(&str, CopyError)> = None;
        if let Err(err) = copy_one("/PhotoData/Photos.sqlite", &local_db, before.main.size) {
            copy_err = Some(("hidden-status metadata", err));
        } else if let Some(wal) = before.wal
            && let Err(err) = copy_one(
                "/PhotoData/Photos.sqlite-wal",
                &temp_dir.path().join("Photos.sqlite-wal"),
                wal.size,
            )
        {
            copy_err = Some(("metadata journal", err));
        } else if let Some(journal) = before.journal
            && let Err(err) = copy_one(
                "/PhotoData/Photos.sqlite-journal",
                &temp_dir.path().join("Photos.sqlite-journal"),
                journal.size,
            )
        {
            copy_err = Some(("metadata journal", err));
        }

        if let Some((label, err)) = copy_err {
            match err {
                CopyError::Cancelled => return Err("Canceled".into()),
                CopyError::Failed(msg) => {
                    // If the phone checkpointed/mutated the DB or WAL mid-copy, retry on the new generation.
                    if attempt + 1 < SNAPSHOT_ATTEMPTS
                        && probe_generation(src).is_ok_and(|now| now != before)
                    {
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    return Err(format!(
                        "Cannot read iPhone {label} ({msg}). No media has been displayed. Return to Devices and try again."
                    )
                    .into());
                }
            }
        }

        if cancel.load(Ordering::Relaxed) {
            return Err("Canceled".into());
        }

        // Re-verify that neither Photos.sqlite nor its WAL/journal changed or checkpointed during copy.
        let after = probe_generation(src)?;
        if before != after {
            if attempt + 1 < SNAPSHOT_ATTEMPTS {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            return Err(
                "iPhone photo database changed while reading hidden-status metadata. No media has been displayed. Return to Devices and try again."
                    .into(),
            );
        }

        prepare_local_snapshot(&local_db).map_err(|e| {
            format!(
                "Cannot prepare iPhone hidden-status database ({e}). No media has been displayed. Return to Devices and try again."
            )
        })?;

        let cancel_flag = cancel.clone();
        return IphoneIndex::read_sqlite(&local_db, move || cancel_flag.load(Ordering::Relaxed));
    }
    Err(
        "Cannot verify consistent iPhone hidden-status metadata. No media has been displayed. Return to Devices and try again."
            .into(),
    )
}

fn load_index(
    session: &AfcSession,
    cache_dir: &Path,
    cancel: &Arc<AtomicBool>,
) -> IoResult<IphoneIndex> {
    snapshot_database(session, cache_dir, cancel)
}

pub fn list_media(
    udid: &str,
    cache_dir: &Path,
    cancel: &Arc<AtomicBool>,
    emit: &impl Fn(Message),
) -> IoResult<usize> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Canceled".into());
    }
    emit(Message::Status("Connecting to iPhone…".into()));
    let session = AfcSession::connect(udid)?;

    emit(Message::Status(
        "Reading iPhone gallery privacy settings…".into(),
    ));
    let index = load_index(&session, cache_dir, cancel)?;

    let mut pending = vec!["/DCIM".to_owned()];
    let mut batch = Vec::new();
    let mut count = 0usize;
    let mut folders = 0usize;
    let mut errors = Vec::new();
    let mut last_update = Instant::now();

    while let Some(folder) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err("Canceled".into());
        }
        let folder_name = folder
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("DCIM")
            .to_owned();
        emit(Message::ScanProgress {
            count,
            folders,
            folder: folder_name.clone(),
        });

        match session.read_dir(&folder) {
            Ok(entries) => {
                for name in entries {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("Canceled".into());
                    }
                    if name.starts_with('.') {
                        continue;
                    }
                    // Skip known non-media sidecar files before making an AFC USB stat RPC.
                    if let Some(ext) = Path::new(&name).extension().and_then(|e| e.to_str()) {
                        let lower = ext.to_ascii_lowercase();
                        if matches!(
                            lower.as_str(),
                            "aae" | "plist" | "thm" | "xmp" | "json" | "txt" | "db" | "sqlite"
                        ) {
                            continue;
                        }
                    }
                    let full_path = format!("{folder}/{name}");
                    let st = match session.stat(&full_path) {
                        Ok(StatOutcome::Found(st)) => st,
                        Ok(StatOutcome::NotFound) => continue,
                        Err(e) => {
                            errors.push(e.to_string());
                            continue;
                        }
                    };
                    if st.is_dir != 0 {
                        pending.push(full_path);
                        continue;
                    }
                    if st.is_reg == 0 {
                        continue;
                    }
                    let ext = Path::new(&name)
                        .extension()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_ascii_lowercase();
                    let video = is_video_ext(&ext);
                    if !video && !is_photo_ext(&ext) {
                        continue;
                    }
                    let rel = full_path.trim_start_matches('/');
                    let visibility = index.visibility(rel);
                    let metadata = index.metadata(rel);
                    let date = format_date_from_unix(st.mtime_secs);
                    batch.push(Item {
                        metadata,
                        visibility,
                        uri: make_uri(udid, &full_path),
                        name,
                        video,
                        size: st.size,
                        modified: st.mtime_secs,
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
            }
            Err(error) => {
                errors.push(error.to_string());
            }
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
            return Err(format!("Could not read iPhone photos: {error}").into());
        }
        emit(Message::Warning(format!(
            "{} folder(s) could not be read: {error}",
            errors.len()
        )));
    }
    emit(Message::Done);
    if count == 0 {
        emit(Message::Warning(
            "The iPhone exposed no photos. Keep it unlocked and tap Trust This Computer, then return to Devices and select it again."
                .into(),
        ));
    }
    Ok(count)
}

pub fn thumbnail_with_session(
    session: &AfcSession,
    afc_path: &str,
    item: &Item,
    cache_dir: &Path,
    cancel: &AtomicBool,
) -> IoResult<Option<PathBuf>> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Canceled".into());
    }
    let target = cache_dir.join(format!("{}.png", key(item)));
    if target.is_file() {
        return Ok(Some(target));
    }
    for candidate in thumbnail_candidates(afc_path) {
        if cancel.load(Ordering::Relaxed) {
            return Err("Canceled".into());
        }
        if let Ok(bytes) = session.read_all_bounded(&candidate, MAX_PREVIEW_BYTES, cancel)
            && !bytes.is_empty()
            && let Ok(Some(saved)) = save_preview_bytes(&bytes, &target, cancel)
        {
            return Ok(Some(saved));
        }
    }
    Ok(None)
}

pub fn prepare_original(
    item: &Item,
    cache_dir: &Path,
    cancel: &AtomicBool,
    emit: &impl Fn(Message),
) -> IoResult<PathBuf> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Canceled".into());
    }
    let directory = cache_dir.join(key(item));
    fs::create_dir_all(&directory)?;
    let name = Path::new(&item.name)
        .file_name()
        .ok_or("Invalid filename")?;
    let target = directory.join(name);
    if fs::metadata(&target).is_ok_and(|meta| meta.is_file() && meta.len() == item.size) {
        emit(Message::Progress {
            current: item.size,
            total: item.size,
        });
        return Ok(target);
    }
    let Some((udid, afc_path)) = parse_uri(&item.uri) else {
        return Err("Invalid iPhone media URI".into());
    };
    let session = AfcSession::connect(udid)?;
    let partial = PartialFile::new(&target);
    let mut last_update = Instant::now();
    emit(Message::Progress {
        current: 0,
        total: item.size,
    });
    session
        .copy_to_file(
            afc_path,
            &partial.0,
            item.size,
            cancel,
            &mut |current, total| {
                if last_update.elapsed() >= Duration::from_millis(100)
                    || (total > 0 && current >= total)
                {
                    last_update = Instant::now();
                    emit(Message::Progress { current, total });
                }
            },
        )
        .map_err(|e| match e {
            CopyError::Cancelled => "Canceled".to_string(),
            CopyError::Failed(msg) => msg,
        })?;
    if cancel.load(Ordering::Relaxed) {
        return Err("Canceled".into());
    }
    preserve_modified(&partial.0, item.modified);
    fs::rename(&partial.0, &target)?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::afc::IbisAfcStat;
    use super::*;
    use crate::devices::Visibility;
    use std::ffi::c_int;

    #[test]
    fn afc_uri_and_thumbnail_candidates_preserve_paths() {
        let uri = make_uri("00008110-001170313652801E", "/DCIM/100APPLE/IMG_0001.HEIC");
        assert_eq!(
            uri,
            "afc://00008110-001170313652801E/DCIM/100APPLE/IMG_0001.HEIC"
        );
        assert_eq!(
            parse_uri(&uri),
            Some(("00008110-001170313652801E", "/DCIM/100APPLE/IMG_0001.HEIC"))
        );
        let candidates = thumbnail_candidates("/DCIM/100APPLE/IMG_0001.HEIC");
        assert_eq!(
            candidates,
            vec![
                "/PhotoData/Thumbnails/V2/DCIM/100APPLE/IMG_0001.HEIC/5005.JPG",
                "/PhotoData/Thumbnails/V2/DCIM/100APPLE/IMG_0001.HEIC/5003.JPG",
                "/PhotoData/Thumbnails/V2/DCIM/100APPLE/IMG_0001.HEIC/5005.jpg",
                "/PhotoData/Thumbnails/V2/DCIM/100APPLE/IMG_0001.HEIC/5003.jpg",
            ]
        );
        assert!(thumbnail_candidates("/Documents/notes.jpg").is_empty());
    }

    #[test]
    fn wal_snapshot_without_shm_preserves_uncheckpointed_hidden_flag() {
        let live_dir = tempfile::tempdir().unwrap();
        let live_db = live_dir.path().join("Photos.sqlite");
        let conn = rusqlite::Connection::open(&live_db).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        conn.execute_batch(
            "CREATE TABLE ZASSET (ZDIRECTORY TEXT, ZFILENAME TEXT, ZHIDDEN INTEGER, ZTRASHEDSTATE INTEGER);
            INSERT INTO ZASSET VALUES ('DCIM/100APPLE', 'IMG_0001.HEIC', 0, 0);",
        )
        .unwrap();
        // Checkpoint initial row into main DB file, then hide it ONLY in the WAL.
        let _ = conn.pragma_query(None, "wal_checkpoint", |_| Ok(()));
        conn.execute(
            "UPDATE ZASSET SET ZHIDDEN = 1 WHERE ZFILENAME = 'IMG_0001.HEIC'",
            [],
        )
        .unwrap();

        // Simulate AFC snapshot: copy ONLY Photos.sqlite and Photos.sqlite-wal (no -shm).
        let snap_dir = tempfile::tempdir().unwrap();
        let snap_db = snap_dir.path().join("Photos.sqlite");
        fs::copy(&live_db, &snap_db).unwrap();
        fs::copy(
            live_dir.path().join("Photos.sqlite-wal"),
            snap_dir.path().join("Photos.sqlite-wal"),
        )
        .unwrap();

        prepare_local_snapshot(&snap_db).unwrap();
        let index = IphoneIndex::read_sqlite(&snap_db, || false).unwrap();
        assert_eq!(
            index.visibility("DCIM/100APPLE/IMG_0001.HEIC"),
            Visibility::Hidden
        );
    }

    #[test]
    fn checkpoint_during_copy_retries_and_withholds_when_unstable() {
        use std::sync::Mutex;

        struct MockPhone {
            dir: PathBuf,
            // Checkpoint/mutate after the first main DB copy, or on every main DB copy.
            checkpoint_on_copy: Mutex<usize>,
            always_mutate: bool,
            dir_sidecar: bool,
            short_read: bool,
            tick: Mutex<u64>,
            conn: Mutex<Option<rusqlite::Connection>>,
        }

        impl MockPhone {
            fn map_path(&self, remote: &str) -> PathBuf {
                let name = remote.strip_prefix("/PhotoData/").unwrap_or(remote);
                self.dir.join(name)
            }
        }

        impl AfcSnapshotSource for MockPhone {
            fn stat_file(&self, path: &str) -> IoResult<StatOutcome> {
                if self.dir_sidecar && path == "/PhotoData/Photos.sqlite-wal" {
                    return Ok(StatOutcome::Found(IbisAfcStat {
                        size: 0,
                        mtime_secs: 10,
                        mtime_ns: 10_000_000_000,
                        is_dir: 1,
                        is_reg: 0,
                    }));
                }
                let local = self.map_path(path);
                let Ok(meta) = fs::metadata(&local) else {
                    return Ok(StatOutcome::NotFound);
                };
                let tick = *self.tick.lock().unwrap();
                Ok(StatOutcome::Found(IbisAfcStat {
                    size: meta.len(),
                    mtime_secs: 1_700_000_000 + tick,
                    mtime_ns: (1_700_000_000 + tick) * 1_000_000_000,
                    is_dir: c_int::from(meta.is_dir()),
                    is_reg: c_int::from(meta.is_file()),
                }))
            }

            fn copy_file(
                &self,
                remote: &str,
                dest: &Path,
                expected_size: u64,
                _cancel: &AtomicBool,
            ) -> Result<(), CopyError> {
                let local = self.map_path(remote);
                let mut bytes = fs::read(&local).map_err(|e| CopyError::Failed(e.to_string()))?;
                if self.short_read && !bytes.is_empty() {
                    bytes.pop();
                }
                fs::write(dest, &bytes).map_err(|e| CopyError::Failed(e.to_string()))?;
                if bytes.len() as u64 != expected_size {
                    return Err(CopyError::Failed(format!(
                        "Incomplete transfer ({} of {expected_size})",
                        bytes.len()
                    )));
                }
                if remote == "/PhotoData/Photos.sqlite" {
                    let mut remaining = self.checkpoint_on_copy.lock().unwrap();
                    if *remaining > 0 {
                        *remaining -= 1;
                        // Simulate phone checkpointing the Hidden update and truncating/removing WAL mid-copy!
                        if let Some(conn) = self.conn.lock().unwrap().take() {
                            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                                .unwrap();
                            drop(conn);
                        }
                        let _ = fs::remove_file(self.dir.join("Photos.sqlite-wal"));
                        *self.tick.lock().unwrap() += 1;
                    } else if self.always_mutate {
                        *self.tick.lock().unwrap() += 1;
                    }
                }
                Ok(())
            }
        }

        // Case 1: Checkpoint happens mid-first-copy (old Photos.sqlite read, then WAL checkpointed & removed).
        // Must NOT accept the stale copy where IMG_0001.HEIC looked Normal; must retry and see Hidden!
        let live_dir = tempfile::tempdir().unwrap();
        let live_db = live_dir.path().join("Photos.sqlite");
        let conn = rusqlite::Connection::open(&live_db).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        conn.execute_batch(
            "CREATE TABLE ZASSET (ZDIRECTORY TEXT, ZFILENAME TEXT, ZHIDDEN INTEGER, ZTRASHEDSTATE INTEGER);
            INSERT INTO ZASSET VALUES ('DCIM/100APPLE', 'IMG_0001.HEIC', 0, 0);",
        )
        .unwrap();
        let _ = conn.pragma_query(None, "wal_checkpoint", |_| Ok(()));
        conn.execute(
            "UPDATE ZASSET SET ZHIDDEN = 1 WHERE ZFILENAME = 'IMG_0001.HEIC'",
            [],
        )
        .unwrap();

        let cache = tempfile::tempdir().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let phone = MockPhone {
            dir: live_dir.path().to_path_buf(),
            checkpoint_on_copy: Mutex::new(1),
            always_mutate: false,
            dir_sidecar: false,
            short_read: false,
            tick: Mutex::new(0),
            conn: Mutex::new(Some(conn)),
        };
        let index = snapshot_database(&phone, cache.path(), &cancel).unwrap();
        assert_eq!(
            index.visibility("DCIM/100APPLE/IMG_0001.HEIC"),
            Visibility::Hidden
        );

        // Case 2: Perpetually mutating phone -> fail closed and withhold listing.
        let unstable = MockPhone {
            dir: live_dir.path().to_path_buf(),
            checkpoint_on_copy: Mutex::new(0),
            always_mutate: true,
            dir_sidecar: false,
            short_read: false,
            tick: Mutex::new(0),
            conn: Mutex::new(None),
        };
        assert!(snapshot_database(&unstable, cache.path(), &cancel).is_err());

        // Case 3: Unexpected non-regular sidecar type -> fail closed.
        let bad_sidecar = MockPhone {
            dir: live_dir.path().to_path_buf(),
            checkpoint_on_copy: Mutex::new(0),
            always_mutate: false,
            dir_sidecar: true,
            short_read: false,
            tick: Mutex::new(0),
            conn: Mutex::new(None),
        };
        assert!(snapshot_database(&bad_sidecar, cache.path(), &cancel).is_err());

        // Case 4: Short read during copy -> fail closed.
        let truncated = MockPhone {
            dir: live_dir.path().to_path_buf(),
            checkpoint_on_copy: Mutex::new(0),
            always_mutate: false,
            dir_sidecar: false,
            short_read: true,
            tick: Mutex::new(0),
            conn: Mutex::new(None),
        };
        assert!(snapshot_database(&truncated, cache.path(), &cancel).is_err());
    }
}
