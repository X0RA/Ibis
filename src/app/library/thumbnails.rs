use crate::media::{
    ImageEntry,
    decoder::{self, Cancellation, DecodeRequest},
};
use sha2::{Digest, Sha256};
use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::{
    collections::VecDeque,
    ffi::c_int,
    path::{Path, PathBuf},
    ptr,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static NEW_WRITES_SINCE_PRUNE: AtomicUsize = AtomicUsize::new(0);
static PRUNING_ACTIVE: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    fn photo_jpeg_encode_rgba(
        rgba: *const u8,
        width: u32,
        height: u32,
        quality: c_int,
        out_buf: *mut *mut u8,
        out_len: *mut usize,
    ) -> c_int;
    fn photo_jpeg_free(buf: *mut u8);
}

fn cache_key_hex(e: &ImageEntry, meta: &std::fs::Metadata) -> String {
    let mut hash = Sha256::new();
    hash.update(e.path.as_os_str().as_encoded_bytes());
    hash.update(format!(
        "v1:{}:{:?}:{}",
        meta.len(),
        meta.modified(),
        e.orientation
    ));
    format!("{:x}", hash.finalize())
}

/// Compute the deterministic thumbnail PNG cache path for `e` given its current filesystem metadata.
pub fn thumbnail_cache_path(e: &ImageEntry, meta: &std::fs::Metadata) -> PathBuf {
    crate::paths::cache_dir()
        .join("thumbnails")
        .join(format!("{}.png", cache_key_hex(e, meta)))
}

/// Compute the TurboJPEG thumbnail cache path for opaque thumbnails.
pub fn thumbnail_jpeg_cache_path(e: &ImageEntry, meta: &std::fs::Metadata) -> PathBuf {
    crate::paths::cache_dir()
        .join("thumbnails")
        .join(format!("{}.jpg", cache_key_hex(e, meta)))
}

/// Return an existing cached thumbnail path (JPEG preferred, then legacy PNG).
pub fn existing_thumbnail_cache_path(e: &ImageEntry, meta: &std::fs::Metadata) -> Option<PathBuf> {
    let jpg = thumbnail_jpeg_cache_path(e, meta);
    if jpg.is_file() {
        return Some(jpg);
    }
    let png = thumbnail_cache_path(e, meta);
    if png.is_file() {
        return Some(png);
    }
    None
}

pub struct DecodedThumb {
    pub cache_path: PathBuf,
    pub buffer: SharedPixelBuffer<Rgba8Pixel>,
}

struct InFlightJob {
    id: u64,
    scan_id: u64,
    path: PathBuf,
    cancel_gen: Arc<AtomicU64>,
}

struct QueueState {
    scan_id: u64,
    next_job_id: u64,
    shutdown: bool,
    pending: VecDeque<ImageEntry>,
    in_flight: Vec<InFlightJob>,
}

/// Shared viewport-prioritized queue that cancels off-screen or stale-scan decodes
/// while preserving in-flight decodes for items still visible in the new viewport.
pub struct RequestQueue {
    state: Mutex<QueueState>,
    wake: Condvar,
}

impl RequestQueue {
    pub fn submit(&self, scan_id: u64, entries: Vec<ImageEntry>) {
        let wanted: std::collections::HashSet<&Path> =
            entries.iter().map(|e| e.path.as_path()).collect();
        let mut q = self.state.lock().unwrap();
        q.scan_id = scan_id;
        // Cancel only in-flight jobs that belong to an older scan or scrolled out of view.
        for job in &q.in_flight {
            if job.scan_id != scan_id || !wanted.contains(job.path.as_path()) {
                job.cancel_gen.store(1, Ordering::Relaxed);
            }
        }
        // Avoid queueing duplicates of items already decoding for this scan.
        let active_paths: std::collections::HashSet<PathBuf> = q
            .in_flight
            .iter()
            .filter(|job| job.scan_id == scan_id && job.cancel_gen.load(Ordering::Relaxed) == 0)
            .map(|job| job.path.clone())
            .collect();
        q.pending = entries
            .into_iter()
            .filter(|e| !active_paths.contains(&e.path))
            .collect();
        if !q.pending.is_empty() {
            self.wake.notify_all();
        }
    }

    fn shutdown(&self) {
        let mut q = self.state.lock().unwrap();
        q.shutdown = true;
        q.pending.clear();
        for job in &q.in_flight {
            job.cancel_gen.store(1, Ordering::Relaxed);
        }
        self.wake.notify_all();
    }
}

pub struct Worker {
    pub requests: Arc<RequestQueue>,
    pub results: mpsc::Receiver<(u64, PathBuf, Result<DecodedThumb, String>)>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.requests.shutdown();
    }
}

impl Worker {
    pub fn new() -> Self {
        let queue = Arc::new(RequestQueue {
            state: Mutex::new(QueueState {
                scan_id: 0,
                next_job_id: 1,
                shutdown: false,
                pending: VecDeque::new(),
                in_flight: Vec::new(),
            }),
            wake: Condvar::new(),
        });
        let (out, results) = mpsc::channel();
        spawn_prune_async();
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(2, 4);
        for idx in 0..workers {
            let queue = queue.clone();
            let out = out.clone();
            let _ = std::thread::Builder::new()
                .name(format!("ibis-thumb-{idx}"))
                .spawn(move || {
                    loop {
                        let (job_id, scan_id, entry, cancel_gen) = {
                            let mut q = queue.state.lock().unwrap();
                            while q.pending.is_empty() && !q.shutdown {
                                q = queue.wake.wait(q).unwrap();
                            }
                            if q.shutdown {
                                break;
                            }
                            let Some(entry) = q.pending.pop_front() else {
                                continue;
                            };
                            let job_id = q.next_job_id;
                            q.next_job_id = q.next_job_id.wrapping_add(1);
                            let cancel_gen = Arc::new(AtomicU64::new(0));
                            let scan_id = q.scan_id;
                            q.in_flight.push(InFlightJob {
                                id: job_id,
                                scan_id,
                                path: entry.path.clone(),
                                cancel_gen: cancel_gen.clone(),
                            });
                            (job_id, scan_id, entry, cancel_gen)
                        };
                        let cancel = Cancellation {
                            generation: cancel_gen,
                            id: 0,
                        };
                        let result = if cancel.cancelled() {
                            Err("Cancelled".into())
                        } else {
                            thumbnail(&entry, &cancel)
                        };
                        {
                            let mut q = queue.state.lock().unwrap();
                            q.in_flight.retain(|job| job.id != job_id);
                        }
                        if cancel.cancelled() {
                            continue;
                        }
                        if out.send((scan_id, entry.path, result)).is_err() {
                            break;
                        }
                    }
                });
        }
        Self {
            requests: queue,
            results,
        }
    }
}

fn has_transparency(img: &image::RgbaImage) -> bool {
    img.as_raw().chunks_exact(4).any(|px| px[3] < 255)
}

fn encode_rgba_jpeg(img: &image::RgbaImage, quality: i32) -> Result<Vec<u8>, String> {
    let mut out_ptr: *mut u8 = ptr::null_mut();
    let mut out_len: usize = 0;
    let rc = unsafe {
        photo_jpeg_encode_rgba(
            img.as_raw().as_ptr(),
            img.width(),
            img.height(),
            quality,
            &mut out_ptr,
            &mut out_len,
        )
    };
    if rc != 0 || out_ptr.is_null() || out_len == 0 {
        return Err("TurboJPEG thumbnail encode failed".into());
    }
    let bytes = unsafe { std::slice::from_raw_parts(out_ptr, out_len) }.to_vec();
    unsafe { photo_jpeg_free(out_ptr) };
    Ok(bytes)
}

/// Write a decoded 256px RGBA thumbnail into the disk cache atomically (TurboJPEG for opaque,
/// PNG for images with alpha). Can also be called by pHash to share decoded thumbnails.
pub fn write_cached_rgba(
    e: &ImageEntry,
    meta: &std::fs::Metadata,
    pixels: &image::RgbaImage,
) -> Result<PathBuf, String> {
    let dir = crate::paths::cache_dir().join("thumbnails");
    let _ = std::fs::create_dir_all(&dir);
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = if has_transparency(pixels) {
        let dest = thumbnail_cache_path(e, meta);
        let tmp = dest.with_extension(format!("{}.{seq}.tmp", std::process::id()));
        pixels
            .save_with_format(&tmp, image::ImageFormat::Png)
            .map_err(|err| err.to_string())?;
        std::fs::rename(&tmp, &dest).map_err(|err| {
            let _ = std::fs::remove_file(&tmp);
            err.to_string()
        })?;
        dest
    } else {
        let dest = thumbnail_jpeg_cache_path(e, meta);
        let bytes = encode_rgba_jpeg(pixels, 85)?;
        write_bytes_atomic(&dest, &bytes, seq)?;
        dest
    };
    maybe_trigger_prune();
    Ok(path)
}

fn write_bytes_atomic(dest: &Path, bytes: &[u8], seq: u64) -> Result<(), String> {
    let tmp = dest.with_extension(format!("{}.{seq}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|err| err.to_string())?;
    std::fs::rename(&tmp, dest).map_err(|err| {
        let _ = std::fs::remove_file(&tmp);
        err.to_string()
    })
}

fn load_cached_rgba(path: &Path) -> Result<SharedPixelBuffer<Rgba8Pixel>, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let img = image::load_from_memory(&bytes)
        .map_err(|e| e.to_string())?
        .into_rgba8();
    Ok(SharedPixelBuffer::clone_from_slice(
        img.as_raw(),
        img.width(),
        img.height(),
    ))
}

fn thumbnail(e: &ImageEntry, cancel: &Cancellation) -> Result<DecodedThumb, String> {
    let meta = std::fs::metadata(&e.path).map_err(|err| err.to_string())?;
    if let Some(cached) = existing_thumbnail_cache_path(e, &meta)
        && let Ok(buffer) = load_cached_rgba(&cached)
    {
        return Ok(DecodedThumb {
            cache_path: cached,
            buffer,
        });
    }
    cancel.check()?;
    let dir = crate::paths::cache_dir().join("thumbnails");
    let _ = std::fs::create_dir_all(&dir);

    if e.video {
        let output = crate::runtime::tool("ffmpeg")
            .args([
                "-v",
                "error",
                "-an",
                "-sn",
                "-skip_frame",
                "nokey",
                "-threads",
                "1",
                "-i",
            ])
            .arg(&e.path)
            .args([
                "-frames:v",
                "1",
                "-vf",
                "scale=256:256:force_original_aspect_ratio=decrease",
                "-f",
                "image2pipe",
                "-vcodec",
                "mjpeg",
                "-q:v",
                "3",
                "-",
            ])
            .output()
            .map_err(|err| err.to_string())?;
        cancel.check()?;
        let jpeg_bytes = if output.status.success() && !output.stdout.is_empty() {
            output.stdout
        } else {
            // Fallback without -skip_frame nokey for unusual streams.
            let retry = crate::runtime::tool("ffmpeg")
                .args(["-v", "error", "-an", "-sn", "-threads", "1", "-i"])
                .arg(&e.path)
                .args([
                    "-frames:v",
                    "1",
                    "-vf",
                    "scale=256:256:force_original_aspect_ratio=decrease",
                    "-f",
                    "image2pipe",
                    "-vcodec",
                    "mjpeg",
                    "-q:v",
                    "3",
                    "-",
                ])
                .output()
                .map_err(|err| err.to_string())?;
            if !retry.status.success() || retry.stdout.is_empty() {
                return Err("No video thumbnail".into());
            }
            retry.stdout
        };
        let img = image::load_from_memory(&jpeg_bytes)
            .map_err(|err| err.to_string())?
            .into_rgba8();
        let dest = thumbnail_jpeg_cache_path(e, &meta);
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let _ = write_bytes_atomic(&dest, &jpeg_bytes, seq);
        maybe_trigger_prune();
        return Ok(DecodedThumb {
            cache_path: dest,
            buffer: SharedPixelBuffer::clone_from_slice(img.as_raw(), img.width(), img.height()),
        });
    }

    let pixels = decoder::decode(
        &DecodeRequest {
            path: &e.path,
            format: &e.format,
            orientation: e.orientation,
            full: false,
            edge: 256,
        },
        cancel,
    )?
    .pixels;
    cancel.check()?;
    let cache_path = write_cached_rgba(e, &meta, &pixels)?;
    let buffer =
        SharedPixelBuffer::clone_from_slice(pixels.as_raw(), pixels.width(), pixels.height());
    Ok(DecodedThumb { cache_path, buffer })
}

fn maybe_trigger_prune() {
    let count = NEW_WRITES_SINCE_PRUNE.fetch_add(1, Ordering::Relaxed) + 1;
    if count.is_multiple_of(256) {
        spawn_prune_async();
    }
}

fn spawn_prune_async() {
    if PRUNING_ACTIVE
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    if std::thread::Builder::new()
        .name("ibis-thumb-prune".into())
        .spawn(|| {
            prune_cache();
            PRUNING_ACTIVE.store(false, Ordering::Release);
        })
        .is_err()
    {
        PRUNING_ACTIVE.store(false, Ordering::Release);
    }
}

/// Bound disk usage to 512 MiB, removing the oldest generated thumbnails first.
fn prune_cache() {
    let Ok(files) = std::fs::read_dir(crate::paths::cache_dir().join("thumbnails")) else {
        return;
    };
    let mut files = files
        .flatten()
        .filter(|e| {
            e.path()
                .extension()
                .is_some_and(|ext| ext == "png" || ext == "jpg")
        })
        .filter_map(|e| {
            e.metadata()
                .ok()
                .map(|m| (e.path(), m.len(), m.modified().ok()))
        })
        .collect::<Vec<_>>();
    let mut size: u64 = files.iter().map(|(_, n, _)| n).sum();
    if size <= 512 * 1024 * 1024 {
        return;
    }
    files.sort_by_key(|(_, _, time)| *time);
    for (path, n, _) in files {
        if size <= 512 * 1024 * 1024 {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            size = size.saturating_sub(n)
        }
    }
}
