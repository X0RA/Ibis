use std::{
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

struct GateState<R> {
    reply: Option<R>,
    cancelled: bool,
}

impl<R> Default for GateState<R> {
    fn default() -> Self {
        Self {
            reply: None,
            cancelled: false,
        }
    }
}

/// Coordinates per-file filename conflict prompts between a worker thread and the UI.
pub struct ConflictGate<R> {
    state: Mutex<GateState<R>>,
    wake: Condvar,
}

impl<R> Default for ConflictGate<R> {
    fn default() -> Self {
        Self {
            state: Mutex::new(GateState::default()),
            wake: Condvar::new(),
        }
    }
}

impl<R> ConflictGate<R> {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn respond(&self, reply: R) {
        let mut state = self.state.lock().unwrap();
        state.reply = Some(reply);
        self.wake.notify_all();
    }

    pub fn cancel(&self) {
        let mut state = self.state.lock().unwrap();
        state.cancelled = true;
        self.wake.notify_all();
    }

    #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
    pub fn wait(&self, is_cancelled: impl Fn() -> bool) -> Option<R> {
        let mut state = self.state.lock().unwrap();
        loop {
            if state.cancelled || is_cancelled() {
                return None;
            }
            if let Some(reply) = state.reply.take() {
                return Some(reply);
            }
            let (guard, _) = self
                .wake
                .wait_timeout(state, Duration::from_millis(100))
                .unwrap();
            state = guard;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuffixStyle {
    /// `IMG_0001 (1).JPG` (used by device imports)
    Paren,
    /// `IMG_0001-1.JPG` (used by batch organize)
    Dash,
}

pub fn path_exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

pub fn split_stem_ext(file_name: &str) -> (&str, Option<&str>) {
    let path = Path::new(file_name);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("file");
    let ext = path.extension().and_then(|e| e.to_str());
    (stem, ext)
}

pub fn format_suffixed_name(stem: &str, ext: Option<&str>, n: u64, style: SuffixStyle) -> String {
    let base = match style {
        SuffixStyle::Paren => format!("{stem} ({n})"),
        SuffixStyle::Dash => format!("{stem}-{n}"),
    };
    match ext {
        Some(ext) if !ext.is_empty() => format!("{base}.{ext}"),
        _ => base,
    }
}

/// Computes the next available unique filename in `dir` using `style`.
pub fn unique_target_path(dir: &Path, file_name: &str, style: SuffixStyle) -> PathBuf {
    let candidate = dir.join(file_name);
    if !path_exists(&candidate) {
        return candidate;
    }
    let (stem, ext) = split_stem_ext(file_name);
    for n in 1u64.. {
        let renamed = format_suffixed_name(stem, ext, n, style);
        let candidate = dir.join(&renamed);
        if !path_exists(&candidate) {
            return candidate;
        }
    }
    unreachable!()
}
