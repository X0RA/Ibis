//! Side-by-side test-conversion controller for photos (true round-trip) and videos
//! (short test clip + exact-PTS native-resolution frame pair inspection).
use crate::media::{
    ImageEntry,
    decoder::Cancellation,
    encode::{PhotoConfig, VideoConfig, format_bytes, format_savings, photo, video},
};
use image::RgbaImage;
use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
};

/// Cap uploaded compare textures to stay safely inside OpenGL MAX_TEXTURE_SIZE (8192)
/// while keeping standard 24–45 MP camera photos 100% unscaled.
const MAX_COMPARE_TEXTURE_EDGE: u32 = 7680;

#[derive(Clone)]
pub struct CachedOriginal {
    pub path: PathBuf,
    pub orientation: u8,
    pub local_rotation: i32,
    pub bake_rotation: bool,
    pub rgba: Arc<RgbaImage>,
    pub orig_buf: SharedPixelBuffer<Rgba8Pixel>,
    pub orig_label: String,
    pub orig_bytes: u64,
    pub orig_mtime_ns: Option<i128>,
    pub format_label: String,
    pub decode_note: String,
}

pub enum CompareMessage {
    PhotoOriginalReady {
        gen_id: u64,
        orig_buf: SharedPixelBuffer<Rgba8Pixel>,
        orig_label: String,
    },
    PhotoConvertedReady {
        gen_id: u64,
        conv_buf: SharedPixelBuffer<Rgba8Pixel>,
        conv_label: String,
        status_note: String,
    },
    VideoOriginalReady {
        gen_id: u64,
        duration: f64,
        orig_buf: SharedPixelBuffer<Rgba8Pixel>,
        orig_label: String,
        clip_start: f64,
    },
    VideoStartFrameReady {
        gen_id: u64,
        orig_buf: SharedPixelBuffer<Rgba8Pixel>,
    },
    VideoStartFrameFailed {
        gen_id: u64,
    },
    VideoClipReady {
        gen_id: u64,
        clip_path: PathBuf,
        clip_start: f64,
        clip_len: f64,
        orig_buf: SharedPixelBuffer<Rgba8Pixel>,
        conv_buf: SharedPixelBuffer<Rgba8Pixel>,
        conv_label: String,
        projection_label: String,
        status_note: String,
    },
    VideoFramePairReady {
        gen_id: u64,
        orig_buf: SharedPixelBuffer<Rgba8Pixel>,
        conv_buf: SharedPixelBuffer<Rgba8Pixel>,
    },
    Error {
        gen_id: u64,
        message: String,
    },
}

struct PhotoCompareJob {
    gen_id: u64,
    entry: ImageEntry,
    local_rotation: i32,
    config: PhotoConfig,
    preserve_metadata: bool,
}

#[derive(Default)]
struct PhotoCompareSlot {
    pending: Mutex<Option<PhotoCompareJob>>,
    shutdown: AtomicBool,
    wake: std::sync::Condvar,
}

pub struct CompareController {
    pub generation: Arc<AtomicU64>,
    pub cancel_flag: Arc<AtomicBool>,
    pub tx: mpsc::Sender<CompareMessage>,
    pub rx: mpsc::Receiver<CompareMessage>,
    pub cached_photo: Arc<Mutex<Option<CachedOriginal>>>,
    pub last_video_clip: Option<VideoClipState>,
    photo_slot: Arc<PhotoCompareSlot>,
}

impl Drop for CompareController {
    fn drop(&mut self) {
        self.photo_slot.shutdown.store(true, Ordering::Release);
        if let Ok(mut guard) = self.photo_slot.pending.lock() {
            *guard = None;
        }
        self.photo_slot.wake.notify_all();
    }
}

#[derive(Clone, Debug)]
pub struct VideoClipState {
    pub source_path: PathBuf,
    pub clip_path: PathBuf,
    pub clip_start: f64,
    pub clip_len: f64,
}

impl Default for CompareController {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        let generation = Arc::new(AtomicU64::new(0));
        let cached_photo: Arc<Mutex<Option<CachedOriginal>>> = Arc::new(Mutex::new(None));
        let photo_slot = Arc::new(PhotoCompareSlot::default());
        {
            let slot = photo_slot.clone();
            let gen_worker = generation.clone();
            let tx_worker = tx.clone();
            let cache_worker = cached_photo.clone();
            let _ = std::thread::Builder::new()
                .name("ibis-photo-compare".into())
                .spawn(move || {
                    loop {
                        let job = {
                            let mut guard = slot.pending.lock().unwrap();
                            while guard.is_none() && !slot.shutdown.load(Ordering::Acquire) {
                                guard = slot.wake.wait(guard).unwrap();
                            }
                            if slot.shutdown.load(Ordering::Acquire) {
                                break;
                            }
                            guard.take().unwrap()
                        };
                        execute_photo_compare(job, &gen_worker, &tx_worker, &cache_worker);
                    }
                });
        }
        Self {
            generation,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            tx,
            rx,
            cached_photo,
            last_video_clip: None,
            photo_slot,
        }
    }
}

fn execute_photo_compare(
    job: PhotoCompareJob,
    generation: &Arc<AtomicU64>,
    tx: &mpsc::Sender<CompareMessage>,
    cache: &Arc<Mutex<Option<CachedOriginal>>>,
) {
    let PhotoCompareJob {
        gen_id,
        entry,
        local_rotation,
        config,
        preserve_metadata,
    } = job;
    let cancel = Cancellation {
        generation: generation.clone(),
        id: gen_id,
    };
    if cancel.cancelled() {
        return;
    }
    let live_meta = std::fs::metadata(&entry.path).ok();
    let live_size = live_meta
        .as_ref()
        .map(|m| m.len())
        .or(entry.file_size)
        .unwrap_or(0);
    let live_mtime = live_meta
        .as_ref()
        .and_then(crate::media::mtime_nanos)
        .or(entry.mtime_ns);
    let existing = cache.lock().unwrap().clone().filter(|c| {
        c.path == entry.path
            && c.orientation == entry.orientation
            && c.local_rotation == local_rotation
            && c.bake_rotation == config.bake_rotation
            && c.orig_bytes == live_size
            && c.orig_mtime_ns == live_mtime
    });

    let cached = match existing {
        Some(c) => {
            // Always publish the cached original for this generation so rapid setting
            // changes can never leave the original pane blank if an earlier message dropped.
            let _ = tx.send(CompareMessage::PhotoOriginalReady {
                gen_id,
                orig_buf: c.orig_buf.clone(),
                orig_label: c.orig_label.clone(),
            });
            c
        }
        None => {
            let orig_bytes = live_size;
            match photo::decode_source_rgba(&entry, local_rotation, config.bake_rotation, &cancel) {
                Ok((rgba, dims, note)) => {
                    let rgba = Arc::new(rgba);
                    let (orig_buf, preview_scaled) = rgba_to_slint_buffer(&rgba);
                    let scale_suffix = if preview_scaled {
                        " · preview scaled"
                    } else {
                        ""
                    };
                    let orig_label = format!(
                        "Original · {} · {}×{} · {}{scale_suffix}",
                        entry.format,
                        dims.0,
                        dims.1,
                        format_bytes(orig_bytes)
                    );
                    let cached = CachedOriginal {
                        path: entry.path.clone(),
                        orientation: entry.orientation,
                        local_rotation,
                        bake_rotation: config.bake_rotation,
                        rgba,
                        orig_buf: orig_buf.clone(),
                        orig_label: orig_label.clone(),
                        orig_bytes,
                        orig_mtime_ns: live_mtime,
                        format_label: entry.format.clone(),
                        decode_note: note,
                    };
                    *cache.lock().unwrap() = Some(cached.clone());
                    let _ = tx.send(CompareMessage::PhotoOriginalReady {
                        gen_id,
                        orig_buf,
                        orig_label,
                    });
                    cached
                }
                Err(err) => {
                    if !cancel.cancelled() {
                        let _ = tx.send(CompareMessage::Error {
                            gen_id,
                            message: err,
                        });
                    }
                    return;
                }
            }
        }
    };

    if cancel.cancelled() {
        return;
    }

    let is_unrotated_jpeg = preserve_metadata
        && cached.format_label.eq_ignore_ascii_case("JPEG")
        && cached.orientation <= 1
        && (!config.bake_rotation || local_rotation.rem_euclid(4) == 0);
    let jpeg_src = is_unrotated_jpeg.then_some(cached.path.as_path());

    let encoded =
        match photo::encode_rgba(&cached.rgba, &config, preserve_metadata, jpeg_src, &cancel) {
            Ok(enc) => enc,
            Err(err) => {
                if !cancel.cancelled() {
                    let _ = tx.send(CompareMessage::Error {
                        gen_id,
                        message: err,
                    });
                }
                return;
            }
        };

    let conv_rgba = match photo::decode_encoded_bytes(&encoded.bytes, config.format, &cancel) {
        Ok(img) => img,
        Err(err) => {
            if !cancel.cancelled() {
                let _ = tx.send(CompareMessage::Error {
                    gen_id,
                    message: err,
                });
            }
            return;
        }
    };

    if cancel.cancelled() {
        return;
    }

    let conv_bytes = encoded.bytes.len() as u64;
    let (conv_buf, _) = rgba_to_slint_buffer(&conv_rgba);
    let savings = format_savings(cached.orig_bytes, conv_bytes);
    let conv_label = format!(
        "{} · {}×{} · {} · {savings}",
        config.format.label(),
        encoded.width,
        encoded.height,
        format_bytes(conv_bytes)
    );
    let mut note = format!("Encoded in {} ms", encoded.elapsed_ms);
    if encoded.lossless_jpeg_transcoded {
        note.push_str(" · Bit-reversible JPEG recompression");
    }
    if !cached.decode_note.is_empty() {
        note.push_str(&format!(" · {}", cached.decode_note));
    }
    let _ = tx.send(CompareMessage::PhotoConvertedReady {
        gen_id,
        conv_buf,
        conv_label,
        status_note: note,
    });
}

impl CompareController {
    pub fn cancel(&mut self) -> u64 {
        self.cancel_flag.store(true, Ordering::Relaxed);
        let next = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        self.cancel_flag = Arc::new(AtomicBool::new(false));
        next
    }

    pub fn clear_video_clip(&mut self) {
        if let Some(clip) = self.last_video_clip.take() {
            let _ = std::fs::remove_file(&clip.clip_path);
        }
    }

    pub fn cleanup_preview_files(&mut self) {
        self.clear_video_clip();
        *self.cached_photo.lock().unwrap() = None;
    }

    /// Loads (or reuses cached) original photo and runs a round-trip encode -> decode compare
    /// on a single persistent worker with a replaceable pending slot.
    pub fn run_photo_compare(
        &mut self,
        entry: ImageEntry,
        local_rotation: i32,
        config: PhotoConfig,
        preserve_metadata: bool,
    ) {
        let gen_id = self.cancel();
        let mut pending = self.photo_slot.pending.lock().unwrap();
        *pending = Some(PhotoCompareJob {
            gen_id,
            entry,
            local_rotation,
            config,
            preserve_metadata,
        });
        self.photo_slot.wake.notify_one();
    }

    /// Loads only the original sample video frame & duration (fast, before encoding a clip).
    pub fn load_video_sample(&mut self, entry: ImageEntry) {
        let gen_id = self.cancel();
        let cancel_flag = self.cancel_flag.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let duration = video::probe_duration_secs(&entry).unwrap_or(10.0);
            if cancel_flag.load(Ordering::Relaxed) {
                return;
            }
            let orig_bytes = std::fs::metadata(&entry.path).map(|m| m.len()).unwrap_or(0);
            let clip_start = if duration > 10.0 {
                (duration * 0.25).min((duration - 5.0).max(0.0))
            } else {
                0.0
            };
            match video::extract_frame_rgba_cancellable(&entry.path, clip_start, &cancel_flag) {
                Ok(frame) => {
                    let dims = (frame.width(), frame.height());
                    let (orig_buf, _) = rgba_to_slint_buffer(&frame);
                    let orig_label = format!(
                        "Original · {} · {}×{} · {}",
                        entry.format,
                        dims.0,
                        dims.1,
                        format_bytes(orig_bytes)
                    );
                    let _ = tx.send(CompareMessage::VideoOriginalReady {
                        gen_id,
                        duration,
                        orig_buf,
                        orig_label,
                        clip_start,
                    });
                }
                Err(err) => {
                    if !cancel_flag.load(Ordering::Relaxed) {
                        let _ = tx.send(CompareMessage::Error {
                            gen_id,
                            message: err,
                        });
                    }
                }
            }
        });
    }

    /// Extracts a single original video frame at `timestamp_secs` so dragging the
    /// "Clip start" slider live-scrubs the left preview pane.
    pub fn preview_video_start_frame(&mut self, entry: ImageEntry, timestamp_secs: f64) {
        let gen_id = self.cancel();
        let cancel_flag = self.cancel_flag.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let ts = timestamp_secs.max(0.0);
            match video::extract_frame_rgba_cancellable(&entry.path, ts, &cancel_flag) {
                Ok(frame) => {
                    let (orig_buf, _) = rgba_to_slint_buffer(&frame);
                    let _ = tx.send(CompareMessage::VideoStartFrameReady { gen_id, orig_buf });
                }
                Err(_) => {
                    if !cancel_flag.load(Ordering::Relaxed) {
                        let _ = tx.send(CompareMessage::VideoStartFrameFailed { gen_id });
                    }
                }
            }
        });
    }

    /// Encodes a short test clip and extracts the aligned original + converted RGBA frame pair.
    pub fn run_video_test_clip(
        &mut self,
        entry: ImageEntry,
        config: VideoConfig,
        preserve_metadata: bool,
        clip_start: f64,
        clip_len: f64,
        inspect_offset: f64,
    ) {
        if let Some(prev) = self.last_video_clip.take() {
            let _ = std::fs::remove_file(&prev.clip_path);
        }
        let gen_id = self.cancel();
        let cancel_flag = self.cancel_flag.clone();
        let tx = self.tx.clone();

        std::thread::spawn(move || {
            let total_dur = video::probe_duration_secs(&entry).unwrap_or(clip_len);
            let orig_bytes = std::fs::metadata(&entry.path).map(|m| m.len()).unwrap_or(0);
            let clamped_start = if total_dur > 0.5 {
                clip_start.clamp(0.0, (total_dur - 0.5).max(0.0))
            } else {
                0.0
            };
            let actual_len = if total_dur > 0.2 {
                clip_len.min((total_dur - clamped_start).max(0.2))
            } else {
                clip_len.min(total_dur.max(0.2))
            };
            let container = if config.codec.compatible_with_container(config.container) {
                config.container
            } else {
                config.codec.default_container()
            };
            let preview_dir = crate::paths::cache_dir().join("convert-preview");
            let _ = std::fs::create_dir_all(&preview_dir);
            let clip_path = preview_dir.join(format!(
                "ibis-clip-{}-{}.{}",
                std::process::id(),
                gen_id,
                container.extension()
            ));

            let enc_res = match video::encode_video(
                &entry.path,
                &clip_path,
                &config,
                preserve_metadata,
                Some((clamped_start, actual_len)),
                &cancel_flag,
                |_| {},
            ) {
                Ok(res) => res,
                Err(err) => {
                    let _ = std::fs::remove_file(&clip_path);
                    if !cancel_flag.load(Ordering::Relaxed) {
                        let _ = tx.send(CompareMessage::Error {
                            gen_id,
                            message: err,
                        });
                    }
                    return;
                }
            };

            let clip_bytes = std::fs::metadata(&clip_path).map(|m| m.len()).unwrap_or(0);
            let offset = inspect_offset.clamp(0.0, (actual_len - 0.05).max(0.0));
            let orig_frame = match video::extract_frame_rgba_cancellable(
                &entry.path,
                clamped_start + offset,
                &cancel_flag,
            ) {
                Ok(f) => f,
                Err(err) => {
                    let _ = std::fs::remove_file(&clip_path);
                    if !cancel_flag.load(Ordering::Relaxed) {
                        let _ = tx.send(CompareMessage::Error {
                            gen_id,
                            message: err,
                        });
                    }
                    return;
                }
            };
            let conv_frame =
                match video::extract_frame_rgba_cancellable(&clip_path, offset, &cancel_flag) {
                    Ok(f) => f,
                    Err(err) => {
                        let _ = std::fs::remove_file(&clip_path);
                        if !cancel_flag.load(Ordering::Relaxed) {
                            let _ = tx.send(CompareMessage::Error {
                                gen_id,
                                message: err,
                            });
                        }
                        return;
                    }
                };

            let est_orig_clip = if total_dur > 0.1 {
                ((orig_bytes as f64) * (actual_len / total_dur)).round() as u64
            } else {
                orig_bytes
            };
            let est_full_conv = if actual_len > 0.1 && total_dur > 0.1 {
                ((clip_bytes as f64) * (total_dur / actual_len)).round() as u64
            } else {
                clip_bytes
            };

            let conv_label = format!(
                "{} ({}) · {}×{} · {} clip ({})",
                config.codec.label(),
                enc_res.encoder_used,
                conv_frame.width(),
                conv_frame.height(),
                format_bytes(clip_bytes),
                format_savings(est_orig_clip, clip_bytes)
            );
            let speed_x = if enc_res.elapsed_ms > 0 {
                actual_len / (enc_res.elapsed_ms as f64 / 1000.0)
            } else {
                0.0
            };
            let projection_label = format!(
                "Est. full video: {} → ~{} ({}) · {:.1}× realtime",
                format_bytes(orig_bytes),
                format_bytes(est_full_conv),
                format_savings(orig_bytes, est_full_conv),
                speed_x
            );
            let status_note = format!(
                "{:.1}s test clip encoded in {:.1}s using {}",
                actual_len,
                enc_res.elapsed_ms as f64 / 1000.0,
                enc_res.encoder_used
            );

            let (orig_buf, _) = rgba_to_slint_buffer(&orig_frame);
            let (conv_buf, _) = rgba_to_slint_buffer(&conv_frame);
            let _ = tx.send(CompareMessage::VideoClipReady {
                gen_id,
                clip_path,
                clip_start: clamped_start,
                clip_len: actual_len,
                orig_buf,
                conv_buf,
                conv_label,
                projection_label,
                status_note,
            });
        });
    }

    /// Re-extracts both aligned frames in parallel at a new offset inside the encoded test clip.
    pub fn scrub_video_frame(&mut self, inspect_offset: f64) {
        let Some(clip) = self.last_video_clip.clone() else {
            return;
        };
        let gen_id = self.cancel();
        let cancel_flag = self.cancel_flag.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let offset = inspect_offset.clamp(0.0, (clip.clip_len - 0.05).max(0.0));
            let (orig_res, conv_res) = std::thread::scope(|scope| {
                let cf1 = &cancel_flag;
                let cf2 = &cancel_flag;
                let src_path = &clip.source_path;
                let clip_path = &clip.clip_path;
                let orig_ts = clip.clip_start + offset;
                let h1 = scope
                    .spawn(move || video::extract_frame_rgba_cancellable(src_path, orig_ts, cf1));
                let h2 = scope
                    .spawn(move || video::extract_frame_rgba_cancellable(clip_path, offset, cf2));
                (
                    h1.join()
                        .unwrap_or_else(|_| Err("Frame extract panicked".into())),
                    h2.join()
                        .unwrap_or_else(|_| Err("Frame extract panicked".into())),
                )
            });
            let orig_frame = match orig_res {
                Ok(f) => f,
                Err(err) => {
                    if !cancel_flag.load(Ordering::Relaxed) {
                        let _ = tx.send(CompareMessage::Error {
                            gen_id,
                            message: err,
                        });
                    }
                    return;
                }
            };
            let conv_frame = match conv_res {
                Ok(f) => f,
                Err(err) => {
                    if !cancel_flag.load(Ordering::Relaxed) {
                        let _ = tx.send(CompareMessage::Error {
                            gen_id,
                            message: err,
                        });
                    }
                    return;
                }
            };
            let (orig_buf, _) = rgba_to_slint_buffer(&orig_frame);
            let (conv_buf, _) = rgba_to_slint_buffer(&conv_frame);
            let _ = tx.send(CompareMessage::VideoFramePairReady {
                gen_id,
                orig_buf,
                conv_buf,
            });
        });
    }
}

fn rgba_to_slint_buffer(img: &RgbaImage) -> (SharedPixelBuffer<Rgba8Pixel>, bool) {
    let long = img.width().max(img.height());
    if long > MAX_COMPARE_TEXTURE_EDGE {
        let scale = f64::from(MAX_COMPARE_TEXTURE_EDGE) / f64::from(long);
        let nw = ((f64::from(img.width()) * scale).round() as u32).max(1);
        let nh = ((f64::from(img.height()) * scale).round() as u32).max(1);
        if let Ok(resized) = photo::resize_rgba(img, nw, nh) {
            return (
                SharedPixelBuffer::clone_from_slice(
                    resized.as_raw(),
                    resized.width(),
                    resized.height(),
                ),
                true,
            );
        }
    }
    (
        SharedPixelBuffer::clone_from_slice(img.as_raw(), img.width(), img.height()),
        false,
    )
}

pub fn cleanup_stale_preview_dir() {
    let dir = crate::paths::cache_dir().join("convert-preview");
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

pub fn clip_length_from_index(index: i32) -> f64 {
    match index {
        0 => 3.0,
        1 => 5.0,
        2 => 10.0,
        _ => 5.0,
    }
}

pub fn sample_file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}
