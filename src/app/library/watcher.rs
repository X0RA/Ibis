use super::{catalog::Edit, thumbnails};
use crate::app::{AppWindow, PAGE_LIBRARY, State, convert, file_actions, organize};
use crate::media::ImageEntry;
use notify::Watcher as _;
use slint::ComponentHandle;
use std::{
    cell::Cell,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

pub(crate) const WATCH_SUPPRESS_TTL: Duration = Duration::from_secs(3);

pub(crate) struct TrashUndoEntry {
    pub(crate) items: file_actions::TrashUndo,
    pub(crate) entry: ImageEntry,
    pub(crate) edit: Option<Edit>,
    pub(crate) folder: PathBuf,
}

pub(crate) enum UndoAction {
    Trash(Vec<TrashUndoEntry>),
    Organize(organize::OrganizeUndoRecord),
    Convert(convert::ConvertUndoRecord),
}

#[derive(Default)]
pub(crate) struct WatcherSuppressor {
    entries: std::collections::HashMap<PathBuf, (usize, Option<Instant>)>,
}

impl WatcherSuppressor {
    fn prune(&mut self, now: Instant) {
        self.entries
            .retain(|_, (active, until)| *active > 0 || until.is_some_and(|t| t > now));
    }

    fn begin_normalized(&mut self, path: PathBuf) {
        let entry = self.entries.entry(path).or_insert((0, None));
        entry.0 += 1;
    }

    fn finish_normalized(&mut self, path: &std::path::Path, now: Instant, ttl: Duration) {
        if let Some(entry) = self.entries.get_mut(path) {
            entry.0 = entry.0.saturating_sub(1);
            let until = now + ttl;
            entry.1 = Some(entry.1.map_or(until, |prev| prev.max(until)));
        }
        self.prune(now);
    }

    fn is_entry_active(active: usize, until: Option<Instant>, now: Instant) -> bool {
        active > 0 || until.is_some_and(|t| t > now)
    }

    fn is_path_suppressed(&self, path: &std::path::Path, now: Instant) -> bool {
        self.entries
            .get(path)
            .is_some_and(|&(active, until)| Self::is_entry_active(active, until, now))
    }

    fn has_suppressed_child(&self, dir: &std::path::Path, now: Instant) -> bool {
        self.entries.iter().any(|(path, &(active, until))| {
            Self::is_entry_active(active, until, now) && path.parent() == Some(dir)
        })
    }

    pub(crate) fn should_notify(
        &mut self,
        event: &notify::Event,
        ignored: &[PathBuf],
        now: Instant,
    ) -> bool {
        if !matches!(
            event.kind,
            notify::EventKind::Create(_)
                | notify::EventKind::Remove(_)
                | notify::EventKind::Modify(_)
        ) {
            return false;
        }
        self.prune(now);
        if event.paths.is_empty() {
            return true;
        }
        let is_modify = matches!(event.kind, notify::EventKind::Modify(_));
        event.paths.iter().any(|path| {
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains(crate::media::scan_filter::CONVERT_TEMP_MARKER))
            {
                return false;
            }
            if ignored.iter().any(|root| path.starts_with(root)) {
                return false;
            }
            if self.entries.is_empty() {
                return true;
            }
            if self.is_path_suppressed(path, now)
                || (is_modify && self.has_suppressed_child(path, now))
            {
                return false;
            }
            let normalized = normalize_watch_path(path);
            !(normalized != *path
                && (self.is_path_suppressed(&normalized, now)
                    || (is_modify && self.has_suppressed_child(&normalized, now))))
        })
    }
}

pub(crate) struct SuppressGuard {
    suppressor: Arc<Mutex<WatcherSuppressor>>,
    paths: Vec<PathBuf>,
    ttl: Duration,
}

impl SuppressGuard {
    pub(crate) fn new(
        suppressor: Arc<Mutex<WatcherSuppressor>>,
        paths: Vec<PathBuf>,
        ttl: Duration,
    ) -> Self {
        let normalized: Vec<PathBuf> = paths.iter().map(|p| normalize_watch_path(p)).collect();
        {
            let mut guard = suppressor.lock().unwrap();
            for path in &normalized {
                guard.begin_normalized(path.clone());
            }
        }
        Self {
            suppressor,
            paths: normalized,
            ttl,
        }
    }
}

impl Drop for SuppressGuard {
    fn drop(&mut self) {
        let now = Instant::now();
        let mut guard = self.suppressor.lock().unwrap();
        for path in &self.paths {
            guard.finish_normalized(path, now, self.ttl);
        }
    }
}

fn normalize_watch_path(path: &std::path::Path) -> PathBuf {
    if let Ok(canon) = crate::paths::canonicalize(path) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(canon_parent) = crate::paths::canonicalize(parent)
    {
        return canon_parent.join(name);
    }
    path.to_path_buf()
}

pub(crate) fn exiftool_temp_path(path: &std::path::Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push("_exiftool_tmp");
    PathBuf::from(name)
}

pub(super) fn start_runtime(
    w: &AppWindow,
    state: Arc<Mutex<State>>,
    operation: Rc<Cell<bool>>,
    suppressor: Arc<Mutex<WatcherSuppressor>>,
    worker: thumbnails::Worker,
    filter_timer: Rc<slint::Timer>,
) -> super::Runtime {
    let weak = w.as_weak();
    let s = state.clone();
    let dirty = Arc::new(AtomicU64::new(0));
    let change = dirty.clone();
    let watch_suppressor = suppressor.clone();
    let ignored = [
        crate::paths::cache_dir(),
        crate::paths::data_dir(),
        crate::paths::data_base().join("Trash"),
    ];
    let mut watcher =
        notify::recommended_watcher(move |event: Result<notify::Event, notify::Error>| {
            if let Ok(e) = event
                && watch_suppressor
                    .lock()
                    .unwrap()
                    .should_notify(&e, &ignored, Instant::now())
            {
                change.fetch_add(1, Ordering::Relaxed);
            }
        })
        .ok();
    let mut watched = PathBuf::new();
    let mut last_dirty = 0;
    let mut changed_at = Instant::now();
    let mut pending_change = false;
    let mut was_paused = false;
    let mut resume_pending = false;
    let mut revision = -1;
    let mut started = Instant::now();
    let mut showing = false;
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(100),
        move || {
            let Some(w) = weak.upgrade() else { return };

            {
                let mut s = s.lock().unwrap();
                for (generation, path, result) in worker.results.try_iter().take(24) {
                    if generation != s.scan_id || !s.all.iter().any(|e| e.path == path) {
                        continue;
                    }
                    match result {
                        Ok(p) => {
                            s.thumbs.insert(path.clone(), p);
                            super::projection::update_row(&w, &s, &path);
                        }
                        Err(_) => {
                            s.failed_thumbs.insert(path);
                        }
                    }
                }
                if s.thumbs.len() > 256 {
                    let keep = s.wanted.clone();
                    let removed = s
                        .thumbs
                        .keys()
                        .filter(|p| !keep.contains(*p))
                        .cloned()
                        .collect::<Vec<_>>();
                    for path in removed {
                        s.thumbs.remove(&path);
                        super::projection::update_row(&w, &s, &path);
                    }
                }
            }
            let folder = PathBuf::from(w.get_folder().as_str());
            if folder != watched && folder.is_dir() {
                if let Some(watcher) = watcher.as_mut() {
                    if !watched.as_os_str().is_empty() {
                        let _ = watcher.unwatch(&watched);
                    }
                    let mode = if s.lock().unwrap().recursive {
                        notify::RecursiveMode::Recursive
                    } else {
                        notify::RecursiveMode::NonRecursive
                    };
                    if let Err(e) = watcher.watch(&folder, mode) {
                        w.set_action_status(format!("Folder watching unavailable: {e}").into());
                    }
                }
                watched = folder.clone();
            }
            let now = dirty.load(Ordering::Relaxed);
            if now != last_dirty {
                last_dirty = now;
                changed_at = Instant::now();
                pending_change = true;
            }
            let paused = w.get_watch_paused();
            if was_paused && !paused {
                // Catch up once, even if the watcher coalesced or dropped events.
                pending_change = true;
                resume_pending = true;
            }
            was_paused = paused;
            if pending_change
                && !paused
                && w.get_active_page() == PAGE_LIBRARY
                && folder.is_dir()
                && (resume_pending || changed_at.elapsed() > Duration::from_millis(700))
                && !s.lock().unwrap().scanning
                && !s.lock().unwrap().duplicate_scanning
                && !s.lock().unwrap().metadata_busy
                && !operation.get()
            {
                pending_change = false;
                resume_pending = false;
                super::scan::start_scan(&w, folder, s.clone());
            }
            if revision != w.get_photo_revision() || showing != w.get_slideshow() {
                revision = w.get_photo_revision();
                showing = w.get_slideshow();
                started = Instant::now();
                if showing && w.get_is_video() {
                    w.invoke_video_pause(false);
                }
            }
            w.set_slide_progress(if w.get_slideshow() && w.get_viewer_open() {
                if w.get_is_video() {
                    (w.get_video_position() / w.get_video_duration().max(0.001)).clamp(0., 1.)
                } else if w.get_photo_loading() {
                    0.
                } else {
                    (started.elapsed().as_secs_f32() / w.get_slide_seconds().max(1) as f32)
                        .clamp(0., 1.)
                }
            } else {
                0.
            });
            if w.get_slideshow() && w.get_viewer_open() {
                let ready = if w.get_is_video() {
                    w.get_video_ended()
                        || !w.get_video_error().is_empty()
                            && started.elapsed().as_secs() >= w.get_slide_seconds().max(1) as u64
                } else {
                    if w.get_photo_loading() {
                        started = Instant::now();
                    }
                    !w.get_photo_loading()
                        && started.elapsed().as_secs() >= w.get_slide_seconds().max(1) as u64
                };
                if ready {
                    if w.get_can_next() {
                        w.invoke_navigate(1);
                    } else {
                        w.set_slideshow(false);
                    }
                }
            }
        },
    );
    super::Runtime {
        _timer: timer,
        _filter_timer: filter_timer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watcher_suppressor_ignores_self_mutations_but_allows_external_events() {
        let mut sup = WatcherSuppressor::default();
        let now = Instant::now();
        let dir = PathBuf::from("/tmp/ibis-watch-unit");
        let self_file = dir.join("shot_001.jpg");
        let sibling_file = dir.join("shot_002.jpg");
        let tmp_file = exiftool_temp_path(&self_file);

        sup.begin_normalized(self_file.clone());
        sup.begin_normalized(tmp_file.clone());

        let ignored: [PathBuf; 0] = [];
        let remove_self = notify::Event {
            kind: notify::EventKind::Remove(notify::event::RemoveKind::File),
            paths: vec![self_file.clone()],
            attrs: Default::default(),
        };
        let modify_tmp = notify::Event {
            kind: notify::EventKind::Create(notify::event::CreateKind::File),
            paths: vec![tmp_file.clone()],
            attrs: Default::default(),
        };
        let modify_dir = notify::Event {
            kind: notify::EventKind::Modify(notify::event::ModifyKind::Metadata(
                notify::event::MetadataKind::WriteTime,
            )),
            paths: vec![dir.clone()],
            attrs: Default::default(),
        };
        let remove_dir = notify::Event {
            kind: notify::EventKind::Remove(notify::event::RemoveKind::Folder),
            paths: vec![dir.clone()],
            attrs: Default::default(),
        };
        let external_create = notify::Event {
            kind: notify::EventKind::Create(notify::event::CreateKind::File),
            paths: vec![sibling_file],
            attrs: Default::default(),
        };

        // While in-flight, self file, temp file, and parent dir Modify are suppressed
        assert!(!sup.should_notify(&remove_self, &ignored, now));
        assert!(!sup.should_notify(&modify_tmp, &ignored, now));
        assert!(!sup.should_notify(&modify_dir, &ignored, now));
        // Unrelated sibling file and folder removal still notify
        assert!(sup.should_notify(&external_create, &ignored, now));
        assert!(sup.should_notify(&remove_dir, &ignored, now));

        // After finish, grace TTL still suppresses until expiry
        let ttl = Duration::from_secs(3);
        sup.finish_normalized(&self_file, now, ttl);
        sup.finish_normalized(&tmp_file, now, ttl);
        assert!(!sup.should_notify(&remove_self, &ignored, now + Duration::from_secs(2)));
        assert!(!sup.should_notify(&modify_dir, &ignored, now + Duration::from_secs(2)));
        // Past TTL, suppression expires cleanly
        assert!(sup.should_notify(&remove_self, &ignored, now + Duration::from_secs(4)));
        assert!(sup.should_notify(&modify_dir, &ignored, now + Duration::from_secs(4)));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_watcher_ignores_self_trashed_and_restored_files() {
        use crate::app::file_actions;

        let dir = tempfile::tempdir().unwrap();
        let dir_path = crate::paths::canonicalize(dir.path()).unwrap();
        let file = dir_path.join("self_delete_test.jpg");
        std::fs::write(&file, b"test-bytes").unwrap();

        // Settle initial directory creation events before attaching watcher
        std::thread::sleep(Duration::from_millis(250));

        let suppressor = Arc::new(Mutex::new(WatcherSuppressor::default()));
        let dirty = Arc::new(AtomicU64::new(0));
        let watch_sup = suppressor.clone();
        let watch_dirty = dirty.clone();
        let ignored: Vec<PathBuf> = Vec::new();
        let mut watcher =
            notify::recommended_watcher(move |event: Result<notify::Event, notify::Error>| {
                if let Ok(e) = event
                    && watch_sup
                        .lock()
                        .unwrap()
                        .should_notify(&e, &ignored, Instant::now())
                {
                    watch_dirty.fetch_add(1, Ordering::Relaxed);
                }
            })
            .unwrap();
        watcher
            .watch(&dir_path, notify::RecursiveMode::NonRecursive)
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        dirty.store(0, Ordering::Relaxed);

        let undo_items = {
            let _guard = SuppressGuard::new(
                suppressor.clone(),
                vec![file.clone()],
                Duration::from_secs(3),
            );
            file_actions::trash_file(&file).unwrap()
        };
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(
            dirty.load(Ordering::Relaxed),
            0,
            "trashing a file should not trigger watcher rescan"
        );

        {
            let _guard = SuppressGuard::new(
                suppressor.clone(),
                vec![file.clone()],
                Duration::from_secs(3),
            );
            file_actions::undo(undo_items).unwrap();
        }
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(
            dirty.load(Ordering::Relaxed),
            0,
            "restoring a file from trash should not trigger watcher rescan"
        );

        // An external file creation should still trigger the watcher
        let external = dir_path.join("external.jpg");
        std::fs::write(&external, b"external").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while dirty.load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            dirty.load(Ordering::Relaxed) > 0,
            "external file creation should still notify the watcher"
        );
    }
}
