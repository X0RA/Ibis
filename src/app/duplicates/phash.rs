//! 63-bit DCT-II perceptual hashing for photos and multi-frame video similarity,
//! plus a bounded cross-platform disk cache.

use crate::{
    app::library::{entry, thumbnails},
    media::{
        ImageEntry,
        decoder::{self, Cancellation, DecodeRequest},
        encode::video::probe_duration_secs,
    },
};
use image::{DynamicImage, GrayImage, RgbaImage};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::Read,
    path::Path,
    process::Stdio,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// 8×8 low-frequency DCT block excluding the DC coefficient `[0, 0]`.
pub const PHASH_BITS: u32 = 63;

/// Widest Hamming distance exposed in the Similar UI (~75% visual similarity).
pub const MAX_SIMILAR_DISTANCE: u32 = 16;

/// Default Strict-Balanced threshold (~90% visual similarity).
pub const DEFAULT_SIMILAR_DISTANCE: u32 = 6;

/// Preset Hamming distances for the setup modal and quick controls.
#[cfg_attr(not(test), allow(dead_code))]
pub const PRESET_NEAR_IDENTICAL_DISTANCE: u32 = 3; // ~95%
pub const PRESET_STRICT_BALANCED_DISTANCE: u32 = 6; // ~90%
pub const PRESET_BALANCED_DISTANCE: u32 = 9; // ~86%
pub const PRESET_LOOSE_DISTANCE: u32 = 13; // ~79%

/// Aspect ratio tolerance when "Ignore different aspect ratios" is enabled (~15%).
pub const ASPECT_RATIO_MAX_RATIO: f64 = 1.15;

/// Minimum luminance standard deviation on the 32×32 grayscale grid to consider
/// a photo or video frame visually informative (guards against solid black/white/flat frames).
const MIN_INFORMATIVE_STDDEV: f64 = 4.0;

/// Persistent cache schema version — bump whenever preprocessing or sampling changes.
const CACHE_VERSION: u32 = 1;

/// Maximum number of cached signatures kept on disk.
const MAX_CACHE_ENTRIES: usize = 50_000;

static CACHE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
static FFMPEG_AVAILABLE: OnceLock<bool> = OnceLock::new();
static DCT_COS_TABLE: OnceLock<[[f64; 32]; 8]> = OnceLock::new();

/// Convert a 63-bit Hamming distance to a rounded visual similarity percentage (`0..=100`).
pub fn similarity_percent(distance: u32) -> u8 {
    let clamped = distance.min(PHASH_BITS);
    (((PHASH_BITS - clamped) * 100 + PHASH_BITS / 2) / PHASH_BITS) as u8
}

/// Convert a similarity percentage (`75..=100`) back into an integer Hamming distance (`0..=MAX_SIMILAR_DISTANCE`).
#[cfg(test)]
pub fn distance_from_percent(percent: i32) -> u32 {
    let p = percent.clamp(0, 100) as u32;
    let dist = ((100 - p) * PHASH_BITS + 50) / 100;
    dist.min(MAX_SIMILAR_DISTANCE)
}

/// Plain-English description of what a given Hamming distance typically matches.
pub fn distance_hint(distance: u32) -> &'static str {
    match distance {
        0..=2 => "Exact copies, lossless format swaps, EXIF edits, and clean resizes.",
        3..=6 => {
            "Default · Compressed exports (WhatsApp, saved Instagram photos), RAW vs JPEG, light edits, and re-encoded videos."
        }
        7..=10 => {
            "Heavier edits, tight handheld burst shots, and mild crops (when aspect ratios aren't locked)."
        }
        _ => {
            "Broad bursts, borders, or full-screen screenshots (turn off aspect ratio lock). Higher false-positive risk; feed screenshots with app UI usually won't match."
        }
    }
}

/// Lightweight, cached check for whether `ffmpeg` is executable (does not probe hardware encoders).
pub fn is_ffmpeg_available() -> bool {
    *FFMPEG_AVAILABLE.get_or_init(|| {
        crate::runtime::tool("ffmpeg")
            .arg("-version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

/// Returns already-probed FFmpeg availability without blocking.
pub fn is_ffmpeg_available_cached() -> Option<bool> {
    FFMPEG_AVAILABLE.get().copied()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhotoSignature {
    pub hash: u64,
    pub low_entropy: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoFrameSlot {
    pub valid: bool,
    pub low_entropy: bool,
    pub hash: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct VideoSignature {
    pub duration_secs: f64,
    pub slots: [VideoFrameSlot; 4],
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum MediaSignature {
    Photo(PhotoSignature),
    Video(VideoSignature),
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComputedSignature {
    pub signature: MediaSignature,
    /// Original display dimensions (orientation/rotation aware) if known.
    pub dimensions: Option<(u32, u32)>,
}

/// Display dimensions for either a photo or a video, accounting for EXIF orientation
/// (photos) and container `Rotation` metadata (portrait phone videos).
pub fn display_dimensions_with_video_rotation(e: &ImageEntry) -> Option<(u32, u32)> {
    if !e.video {
        return entry::dimensions(e);
    }
    let raw_w = e.metadata["ImageWidth"]
        .as_u64()
        .or_else(|| e.metadata["ImageWidth"].as_f64().map(|v| v as u64))
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v > 0)?;
    let raw_h = e.metadata["ImageHeight"]
        .as_u64()
        .or_else(|| e.metadata["ImageHeight"].as_f64().map(|v| v as u64))
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v > 0)?;
    let rot = video_rotation_degrees(e);
    if matches!(rot.rem_euclid(180), 90) {
        Some((raw_h, raw_w))
    } else {
        Some((raw_w, raw_h))
    }
}

fn video_rotation_degrees(e: &ImageEntry) -> i32 {
    if let Some(n) = e.metadata["Rotation"].as_i64() {
        return n as i32;
    }
    if let Some(n) = e.metadata["Rotation"].as_f64()
        && n.is_finite()
    {
        return n.round() as i32;
    }
    if let Some(s) = e.metadata["Rotation"].as_str()
        && let Ok(n) = s.trim().parse::<f64>()
        && n.is_finite()
    {
        return n.round() as i32;
    }
    0
}

/// Returns true if two optional `(width, height)` dimensions have compatible aspect ratios.
/// Missing dimensions are treated conservatively as compatible so metadata-less files aren't dropped.
pub fn aspect_ratios_compatible(a: Option<(u32, u32)>, b: Option<(u32, u32)>) -> bool {
    let (Some((aw, ah)), Some((bw, bh))) = (a, b) else {
        return true;
    };
    if aw == 0 || ah == 0 || bw == 0 || bh == 0 {
        return true;
    }
    let ar_a = f64::from(aw) / f64::from(ah);
    let ar_b = f64::from(bw) / f64::from(bh);
    let ratio = if ar_a >= ar_b {
        ar_a / ar_b
    } else {
        ar_b / ar_a
    };
    ratio <= ASPECT_RATIO_MAX_RATIO
}

/// Returns true if two video durations are close enough to be candidate visual matches.
pub fn duration_compatible(a: f64, b: f64) -> bool {
    if !a.is_finite() || !b.is_finite() || a <= 0.0 || b <= 0.0 {
        return false;
    }
    let max_d = a.max(b);
    let tol = (max_d * 0.05).clamp(1.5, 15.0);
    (a - b).abs() <= tol
}

/// Hamming distance between two 63-bit photo signatures, returning `None` if either
/// image is low-entropy (solid black/white/flat) so flat scenes don't false-cluster.
#[cfg(test)]
pub fn photo_pair_distance(a: PhotoSignature, b: PhotoSignature) -> Option<u32> {
    if a.low_entropy || b.low_entropy {
        return None;
    }
    Some((a.hash ^ b.hash).count_ones())
}

/// Visual distance between two multi-frame video signatures, returning `None` when
/// durations disagree, there is insufficient informative frame overlap, or individual
/// frames diverge too far from `max_distance`.
#[cfg(test)]
pub fn video_pair_distance(a: VideoSignature, b: VideoSignature, max_distance: u32) -> Option<u32> {
    let (mean, min_threshold) = video_pair_match_stats(a, b, max_distance)?;
    if min_threshold <= max_distance {
        Some(mean)
    } else {
        None
    }
}

/// Returns `(mean_distance, min_passing_threshold)` for a video pair up to `max_distance`,
/// where `min_passing_threshold` is the tightest integer Hamming threshold `t` at which
/// BOTH `mean_distance <= t` AND at least `ceil(3/4 * informative)` slots satisfy `d <= t + 4`.
/// Storing `min_passing_threshold` ensures live slider tightening enforces the exact
/// per-frame agreement rule rather than only the mean.
pub fn video_pair_match_stats(
    a: VideoSignature,
    b: VideoSignature,
    max_distance: u32,
) -> Option<(u32, u32)> {
    if !duration_compatible(a.duration_secs, b.duration_secs) {
        return None;
    }
    let mut distances = [0u32; 4];
    let mut informative_count = 0usize;
    let mut valid_overlap = 0usize;

    for i in 0..4 {
        let sa = a.slots[i];
        let sb = b.slots[i];
        if !sa.valid || !sb.valid {
            continue;
        }
        valid_overlap += 1;
        if sa.low_entropy && sb.low_entropy {
            continue;
        }
        // If one clip has a real frame and the other is solid blank at the same timestamp,
        // treat that slot as maximally distant.
        let dist = if sa.low_entropy != sb.low_entropy {
            PHASH_BITS
        } else {
            (sa.hash ^ sb.hash).count_ones()
        };
        distances[informative_count] = dist;
        informative_count += 1;
    }

    let min_dur = a.duration_secs.min(b.duration_secs);
    let required_informative = if min_dur >= 1.5 { 2 } else { 1 };
    if valid_overlap == 0 || informative_count < required_informative {
        return None;
    }

    let sum: u32 = distances[..informative_count].iter().copied().sum();
    let mean = (sum + (informative_count as u32) / 2) / (informative_count as u32);
    if mean > max_distance {
        return None;
    }

    // Require at least ceil(3/4 * informative_count) slots within `t + 4`, i.e., the
    // `required_agree`-th smallest slot distance `d_k` satisfies `d_k <= t + 4` => `t >= d_k - 4`.
    let mut sorted = distances;
    sorted[..informative_count].sort_unstable();
    let required_agree = (informative_count * 3).div_ceil(4);
    let kth_dist = sorted[required_agree - 1];
    let min_threshold = mean.max(kth_dist.saturating_sub(4));
    if min_threshold <= max_distance {
        Some((mean, min_threshold))
    } else {
        None
    }
}

fn dct_cos_table() -> &'static [[f64; 32]; 8] {
    DCT_COS_TABLE.get_or_init(|| {
        let mut table = [[0.0f64; 32]; 8];
        for (k, row) in table.iter_mut().enumerate() {
            for (n, cell) in row.iter_mut().enumerate() {
                *cell = (std::f64::consts::PI * (2 * n + 1) as f64 * k as f64 / 64.0).cos();
            }
        }
        table
    })
}

/// Compute a 63-bit DCT-II perceptual hash and blank/low-entropy flag from an exact
/// 32×32 grayscale buffer (`1024` bytes, row-major).
pub fn phash_from_gray32(pixels: &[u8; 1024]) -> PhotoSignature {
    let mut sum = 0.0f64;
    let mut sum_sq = 0.0f64;
    for &p in pixels {
        let v = f64::from(p);
        sum += v;
        sum_sq += v * v;
    }
    let mean = sum / 1024.0;
    let variance = (sum_sq / 1024.0 - mean * mean).max(0.0);
    let low_entropy = variance.sqrt() < MIN_INFORMATIVE_STDDEV;

    let cos = dct_cos_table();

    // 1D DCT-II across each of the 32 rows, keeping only frequencies u = 0..8.
    let mut temp = [[0.0f64; 8]; 32];
    for y in 0..32 {
        let row = &pixels[y * 32..(y + 1) * 32];
        for u in 0..8 {
            let mut acc = 0.0f64;
            for x in 0..32 {
                acc += f64::from(row[x]) * cos[u][x];
            }
            temp[y][u] = acc;
        }
    }

    // 1D DCT-II down each of the 8 columns, keeping frequencies v = 0..8.
    let mut ac = [0.0f64; 63];
    let mut idx = 0usize;
    for (v, cos_v) in cos.iter().enumerate() {
        for u in 0..8 {
            if v == 0 && u == 0 {
                continue;
            }
            let mut acc = 0.0f64;
            for (y, temp_row) in temp.iter().enumerate() {
                acc += temp_row[u] * cos_v[y];
            }
            ac[idx] = acc;
            idx += 1;
        }
    }

    let mut sorted = ac;
    sorted.sort_by(f64::total_cmp);
    let median = sorted[31];

    let mut hash = 0u64;
    for (bit, &coeff) in ac.iter().enumerate() {
        if coeff > median {
            hash |= 1u64 << bit;
        }
    }
    PhotoSignature { hash, low_entropy }
}

/// Compute a photo's 63-bit DCT pHash from an oriented sRGB `RgbaImage`.
pub fn phash_from_rgba(rgba: &RgbaImage) -> Result<PhotoSignature, String> {
    let w = rgba.width();
    let h = rgba.height();
    if w == 0 || h == 0 {
        return Err("Empty image".into());
    }
    let raw = rgba.as_raw();
    let mut gray_buf = Vec::with_capacity((w as usize) * (h as usize));
    for px in raw.as_chunks::<4>().0 {
        // Rec.709 integer luma approximation: 0.2126*R + 0.7152*G + 0.0722*B
        let y =
            (54u32 * u32::from(px[0]) + 183u32 * u32::from(px[1]) + 19u32 * u32::from(px[2]) + 128)
                >> 8;
        gray_buf.push(y as u8);
    }
    let gray = GrayImage::from_raw(w, h, gray_buf).ok_or("Invalid grayscale buffer")?;
    let resized = resize_gray_to_32(gray)?;
    let arr: &[u8; 1024] = resized
        .as_raw()
        .as_slice()
        .try_into()
        .map_err(|_| "Unexpected 32×32 grayscale buffer length")?;
    Ok(phash_from_gray32(arr))
}

fn resize_gray_to_32(gray: GrayImage) -> Result<GrayImage, String> {
    if gray.width() == 32 && gray.height() == 32 {
        return Ok(gray);
    }
    thread_local! {
        static PHASH_RESIZER: std::cell::RefCell<fast_image_resize::Resizer> =
            std::cell::RefCell::new(fast_image_resize::Resizer::new());
    }
    let src = DynamicImage::ImageLuma8(gray);
    let mut dst = DynamicImage::new_luma8(32, 32);
    let options = fast_image_resize::ResizeOptions::new().resize_alg(
        fast_image_resize::ResizeAlg::Convolution(fast_image_resize::FilterType::Box),
    );
    PHASH_RESIZER
        .with(|r| r.borrow_mut().resize(&src, &mut dst, &options))
        .map_err(|e| e.to_string())?;
    Ok(dst.into_luma8())
}

/// Compute a photo signature, reusing an existing 256px cached thumbnail when available
/// and sharing newly decoded 256px thumbnails into the disk cache atomically.
pub fn hash_photo(
    e: &ImageEntry,
    meta: &fs::Metadata,
    cancel: &Cancellation,
) -> Result<ComputedSignature, String> {
    cancel.check()?;
    let catalog_dims = display_dimensions_with_video_rotation(e);

    if let Some(thumb_path) = thumbnails::existing_thumbnail_cache_path(e, meta)
        && let Ok(bytes) = fs::read(&thumb_path)
        && let Ok(img) = image::load_from_memory(&bytes)
    {
        cancel.check()?;
        let rgba = img.into_rgba8();
        let sig = phash_from_rgba(&rgba)?;
        let dims = catalog_dims.or_else(|| {
            let (tw, th) = (rgba.width(), rgba.height());
            if tw > 0 && th > 0 {
                Some((tw, th))
            } else {
                None
            }
        });
        return Ok(ComputedSignature {
            signature: MediaSignature::Photo(sig),
            dimensions: dims,
        });
    }

    let decoded = decoder::decode(
        &DecodeRequest {
            path: &e.path,
            format: &e.format,
            orientation: e.orientation,
            full: false,
            edge: 256,
        },
        cancel,
    )?;
    cancel.check()?;
    let _ = thumbnails::write_cached_rgba(e, meta, &decoded.pixels);
    let sig = phash_from_rgba(&decoded.pixels)?;
    let dims = catalog_dims.or_else(|| {
        let (ow, oh) = decoded.original;
        if ow > 0 && oh > 0 {
            Some((ow, oh))
        } else {
            None
        }
    });
    Ok(ComputedSignature {
        signature: MediaSignature::Photo(sig),
        dimensions: dims,
    })
}

/// Choose up to 4 sample timestamps (in seconds) clamped safely inside `[0, duration)`
/// so short clips don't seek past the last frame.
pub fn video_sample_timestamps(duration_secs: f64) -> [Option<f64>; 4] {
    if !duration_secs.is_finite() || duration_secs <= 0.0 {
        return [Some(0.0), None, None, None];
    }
    if duration_secs < 1.2 {
        let max_t = (duration_secs - 0.15).max(0.0);
        let raw = [
            (duration_secs * 0.15).min(max_t),
            (duration_secs * 0.50).min(max_t),
            (duration_secs * 0.78).min(max_t),
        ];
        let mut out = [None; 4];
        let mut count = 0usize;
        for t in raw {
            let duplicate =
                (0..count).any(|i| out[i].is_some_and(|prev: f64| (prev - t).abs() < 0.08));
            if !duplicate {
                out[count] = Some(t);
                count += 1;
            }
        }
        return out;
    }
    let max_t = (duration_secs - 0.25).max(0.05);
    let fracs = [0.15, 0.38, 0.62, 0.85];
    let mut out = [None; 4];
    for (i, frac) in fracs.into_iter().enumerate() {
        out[i] = Some((duration_secs * frac).clamp(0.05, max_t));
    }
    out
}

/// Extract a single 32×32 grayscale frame from `path` at `timestamp_secs` using a
/// cooperatively cancellable FFmpeg child process.
fn extract_video_gray32_slot(
    path: &Path,
    timestamp_secs: f64,
    is_cancelled: &Arc<AtomicBool>,
) -> Result<Option<[u8; 1024]>, String> {
    if is_cancelled.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let mut cmd = crate::runtime::tool("ffmpeg");
    cmd.args(["-hide_banner", "-v", "error", "-nostdin"]);
    if timestamp_secs > 0.01 {
        cmd.args(["-ss", &format!("{timestamp_secs:.3}")]);
    }
    cmd.arg("-i")
        .arg(path)
        .args([
            "-map",
            "0:v:0",
            "-an",
            "-sn",
            "-dn",
            "-frames:v",
            "1",
            "-vf",
            "scale=32:32:flags=area,setsar=1,format=gray",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "gray",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("FFmpeg spawn failed: {e}"))?;
    let mut stdout = child.stdout.take().ok_or("Missing FFmpeg stdout pipe")?;

    // Drain stdout on a short helper thread so waiting for child exit can't deadlock on pipe fill.
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::with_capacity(1024);
        let _ = stdout.by_ref().take(2048).read_to_end(&mut buf);
        buf
    });

    let status = loop {
        if is_cancelled.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Err("Cancelled".into());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(12)),
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(format!("FFmpeg wait failed: {err}"));
            }
        }
    };

    let bytes = reader.join().unwrap_or_default();
    if !status.success() || bytes.len() < 1024 {
        return Ok(None);
    }
    let arr: [u8; 1024] = bytes[..1024]
        .try_into()
        .map_err(|_| "Unexpected frame byte length")?;
    Ok(Some(arr))
}

/// Compute a 4-slot video perceptual signature with explicit per-slot validity masks.
pub fn hash_video(
    e: &ImageEntry,
    known_duration: Option<f64>,
    is_cancelled: &Arc<AtomicBool>,
) -> Result<ComputedSignature, String> {
    if is_cancelled.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let duration = known_duration
        .filter(|d| d.is_finite() && *d > 0.0)
        .or_else(|| probe_duration_secs(e))
        .ok_or_else(|| "Video duration unavailable".to_string())?;
    let timestamps = video_sample_timestamps(duration);
    let mut slots = [VideoFrameSlot::default(); 4];
    let mut any_valid = false;

    for (i, ts_opt) in timestamps.into_iter().enumerate() {
        let Some(ts) = ts_opt else {
            continue;
        };
        if let Some(frame) = extract_video_gray32_slot(&e.path, ts, is_cancelled)? {
            let sig = phash_from_gray32(&frame);
            slots[i] = VideoFrameSlot {
                valid: true,
                low_entropy: sig.low_entropy,
                hash: sig.hash,
            };
            any_valid = true;
        }
    }

    // Fallback to frame 0 if every seeked timestamp came back empty (e.g. broken index).
    if !any_valid && let Some(frame) = extract_video_gray32_slot(&e.path, 0.0, is_cancelled)? {
        let sig = phash_from_gray32(&frame);
        slots[0] = VideoFrameSlot {
            valid: true,
            low_entropy: sig.low_entropy,
            hash: sig.hash,
        };
        any_valid = true;
    }

    if !any_valid {
        return Err("Could not extract any video frames".into());
    }

    Ok(ComputedSignature {
        signature: MediaSignature::Video(VideoSignature {
            duration_secs: duration,
            slots,
        }),
        dimensions: display_dimensions_with_video_rotation(e),
    })
}

/// Probe duration without running frame extraction — used for Stage A duration bucketing.
pub fn resolve_video_duration(e: &ImageEntry) -> Option<f64> {
    probe_duration_secs(e).filter(|d| d.is_finite() && *d > 0.0)
}

/// Given `(index, duration)` pairs for videos in scope, returns the set of indices that
/// have at least one other video within `duration_compatible`.
pub fn duration_candidate_indices(durations: &[(usize, f64)]) -> Vec<usize> {
    if durations.len() < 2 {
        return Vec::new();
    }
    let mut sorted = durations.to_vec();
    sorted.sort_by(|a, b| a.1.total_cmp(&b.1));
    let mut keep = vec![false; sorted.len()];
    for i in 0..sorted.len() {
        if i + 1 < sorted.len() && duration_compatible(sorted[i].1, sorted[i + 1].1) {
            keep[i] = true;
            keep[i + 1] = true;
        }
    }
    sorted
        .into_iter()
        .enumerate()
        .filter(|(i, _)| keep[*i])
        .map(|(_, (orig_idx, _))| orig_idx)
        .collect()
}

// ---------------------------------------------------------------------------
// Persistent cross-platform signature cache
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedRecord {
    sig: ComputedSignature,
    last_seen: u64,
}

#[derive(Default, Serialize, Deserialize)]
struct DiskCachePayload {
    version: u32,
    entries: HashMap<String, CachedRecord>,
}

pub struct PhashCache {
    path: std::path::PathBuf,
    entries: HashMap<String, CachedRecord>,
    dirty: bool,
    use_sqlite: bool,
    pending_sqlite: Vec<(String, String)>,
}

impl PhashCache {
    pub fn load_default() -> Self {
        if crate::app::library::catalog_db::is_available() {
            return Self {
                path: crate::paths::cache_dir().join("phash-cache-v1.json"),
                entries: HashMap::new(),
                dirty: false,
                use_sqlite: true,
                pending_sqlite: Vec::new(),
            };
        }
        Self::load(crate::paths::cache_dir().join("phash-cache-v1.json"))
    }

    pub fn load(path: std::path::PathBuf) -> Self {
        let entries = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<DiskCachePayload>(&bytes).ok())
            .filter(|payload| payload.version == CACHE_VERSION)
            .map(|payload| payload.entries)
            .unwrap_or_default();
        Self {
            path,
            entries,
            dirty: false,
            use_sqlite: false,
            pending_sqlite: Vec::new(),
        }
    }

    pub fn key(
        path: &Path,
        size: u64,
        mtime: Option<SystemTime>,
        orientation: u8,
        video: bool,
    ) -> String {
        let mtime_nanos = mtime
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0u128, |d| d.as_nanos());
        let mut h = Sha256::new();
        h.update(path.as_os_str().as_encoded_bytes());
        h.update(b"\0");
        h.update(CACHE_VERSION.to_le_bytes());
        h.update(size.to_le_bytes());
        h.update(mtime_nanos.to_le_bytes());
        h.update([orientation, u8::from(video)]);
        format!("{:x}", h.finalize())
    }

    /// Pre-loads a batch of cache keys from SQLite into memory in one chunked WAL query
    /// so `get()` hits RAM directly instead of issuing one SQLite query per candidate.
    pub fn preload(&mut self, keys: &[String]) {
        if !self.use_sqlite || keys.is_empty() {
            return;
        }
        let missing: Vec<(String, u64, i128, bool)> = keys
            .iter()
            .filter(|k| !self.entries.contains_key(k.as_str()))
            .map(|k| (k.clone(), CACHE_VERSION as u64, 0, false))
            .collect();
        if missing.is_empty() {
            return;
        }
        let loaded = crate::app::library::catalog_db::phash_load_batch(&missing);
        let now = now_unix_secs();
        for (key, payload) in loaded {
            if let Ok(sig) = serde_json::from_str::<ComputedSignature>(&payload) {
                self.entries.insert(
                    key,
                    CachedRecord {
                        sig,
                        last_seen: now,
                    },
                );
            }
        }
    }

    pub fn get(&mut self, key: &str) -> Option<ComputedSignature> {
        if let Some(rec) = self.entries.get_mut(key) {
            rec.last_seen = now_unix_secs();
            return Some(rec.sig);
        }
        None
    }

    pub fn insert(&mut self, key: String, sig: ComputedSignature) {
        if self.use_sqlite
            && let Ok(payload) = serde_json::to_string(&sig)
        {
            self.pending_sqlite.push((key.clone(), payload));
        }
        self.entries.insert(
            key,
            CachedRecord {
                sig,
                last_seen: now_unix_secs(),
            },
        );
        self.dirty = true;
    }

    pub fn save_if_dirty(&mut self) {
        if !self.dirty {
            return;
        }
        if self.use_sqlite {
            if !self.pending_sqlite.is_empty() {
                let batch: Vec<(String, u64, i128, bool, String)> = self
                    .pending_sqlite
                    .drain(..)
                    .map(|(k, payload)| (k, CACHE_VERSION as u64, 0, false, payload))
                    .collect();
                crate::app::library::catalog_db::phash_upsert_batch(&batch);
            }
            self.dirty = false;
            return;
        }
        if self.entries.len() > MAX_CACHE_ENTRIES {
            let mut order: Vec<(String, u64)> = self
                .entries
                .iter()
                .map(|(k, v)| (k.clone(), v.last_seen))
                .collect();
            order.sort_by_key(|(_, seen)| *seen);
            let drop_count = self.entries.len().saturating_sub(MAX_CACHE_ENTRIES);
            for (k, _) in order.into_iter().take(drop_count) {
                self.entries.remove(&k);
            }
        }
        let Some(parent) = self.path.parent() else {
            return;
        };
        if fs::create_dir_all(parent).is_err() {
            return;
        }
        let payload = DiskCachePayload {
            version: CACHE_VERSION,
            entries: std::mem::take(&mut self.entries),
        };
        let encoded = serde_json::to_vec(&payload);
        self.entries = payload.entries;
        let Ok(bytes) = encoded else {
            return;
        };
        let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = self
            .path
            .with_extension(format!("{}.{seq}.tmp", std::process::id()));
        if fs::write(&tmp, bytes).is_ok() && fs::rename(&tmp, &self.path).is_ok() {
            self.dirty = false;
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn make_pattern_image(w: u32, h: u32, brightness_shift: i16, variant: u8) -> RgbaImage {
        let mut img = RgbaImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let fx = x as f64 / w as f64;
                let fy = y as f64 / h as f64;
                let base = match variant {
                    0 => {
                        // Diagonal mountain-like gradient with bright sky and dark foreground
                        if fy < 0.45 + 0.15 * (fx * 4.0).sin() {
                            210.0 - fy * 120.0
                        } else {
                            45.0 + fx * 60.0 + (fy - 0.5) * 40.0
                        }
                    }
                    1 => {
                        // Completely different: bright center circle on dark background
                        let dx = fx - 0.5;
                        let dy = fy - 0.5;
                        if dx * dx + dy * dy < 0.08 {
                            235.0
                        } else {
                            25.0 + 30.0 * (fx * 6.0).cos()
                        }
                    }
                    _ => {
                        // Vertical stripes
                        if ((fx * 6.0) as u32).is_multiple_of(2) {
                            220.0
                        } else {
                            30.0
                        }
                    }
                };
                let v = (base as i16 + brightness_shift).clamp(0, 255) as u8;
                img.put_pixel(x, y, Rgba([v, v, v, 255]));
            }
        }
        img
    }

    #[test]
    fn identical_resized_and_brightness_adjusted_photos_match_closely() {
        let orig = make_pattern_image(256, 192, 0, 0);
        let resized = make_pattern_image(96, 72, 0, 0);
        let brighter = make_pattern_image(256, 192, 24, 0);
        let different = make_pattern_image(256, 192, 0, 1);

        let h_orig = phash_from_rgba(&orig).unwrap();
        let h_resized = phash_from_rgba(&resized).unwrap();
        let h_bright = phash_from_rgba(&brighter).unwrap();
        let h_diff = phash_from_rgba(&different).unwrap();

        assert!(!h_orig.low_entropy);
        assert_eq!(photo_pair_distance(h_orig, h_orig), Some(0));
        assert!(photo_pair_distance(h_orig, h_resized).unwrap() <= 2);
        assert!(photo_pair_distance(h_orig, h_bright).unwrap() <= 4);
        assert!(photo_pair_distance(h_orig, h_diff).unwrap() >= 18);
    }

    #[test]
    fn blank_flat_images_are_flagged_low_entropy_and_do_not_match() {
        let black = RgbaImage::from_pixel(128, 128, Rgba([0, 0, 0, 255]));
        let dark_gray = RgbaImage::from_pixel(128, 128, Rgba([10, 10, 10, 255]));
        let h_black = phash_from_rgba(&black).unwrap();
        let h_dark = phash_from_rgba(&dark_gray).unwrap();
        assert!(h_black.low_entropy);
        assert!(h_dark.low_entropy);
        assert_eq!(photo_pair_distance(h_black, h_dark), None);
    }

    #[test]
    fn similarity_percent_and_distance_round_trip_cleanly() {
        assert_eq!(similarity_percent(0), 100);
        assert_eq!(similarity_percent(PRESET_NEAR_IDENTICAL_DISTANCE), 95);
        assert_eq!(similarity_percent(DEFAULT_SIMILAR_DISTANCE), 90);
        assert_eq!(similarity_percent(MAX_SIMILAR_DISTANCE), 75);
        assert_eq!(distance_from_percent(100), 0);
        assert_eq!(distance_from_percent(90), 6);
        assert_eq!(distance_from_percent(75), 16);
    }

    #[test]
    fn aspect_ratio_and_video_rotation_behave_as_expected() {
        assert!(aspect_ratios_compatible(
            Some((6000, 4000)),
            Some((3000, 2000))
        ));
        assert!(aspect_ratios_compatible(
            Some((6024, 4024)),
            Some((6000, 4000))
        ));
        assert!(!aspect_ratios_compatible(
            Some((1920, 1080)),
            Some((1600, 1200))
        ));
        assert!(!aspect_ratios_compatible(
            Some((4000, 3000)),
            Some((3000, 4000))
        ));

        let rotated_video = ImageEntry {
            path: std::path::PathBuf::from("portrait.mov"),
            format: "MOV".into(),
            orientation: 1,
            video: true,
            date: None,
            metadata: std::sync::Arc::new(serde_json::json!({
                "ImageWidth": 1920,
                "ImageHeight": 1080,
                "Rotation": 90
            })),
            source: "EXIF",
            file_size: None,
            mtime_ns: None,
        };
        assert_eq!(
            display_dimensions_with_video_rotation(&rotated_video),
            Some((1080, 1920))
        );
    }

    #[test]
    fn duration_bucketing_skips_unique_clips() {
        let durations = vec![(0, 10.0), (1, 45.0), (2, 10.8), (3, 120.0)];
        let mut cands = duration_candidate_indices(&durations);
        cands.sort_unstable();
        assert_eq!(cands, vec![0, 2]);
    }

    #[test]
    fn video_pair_distance_requires_informative_slot_agreement() {
        let slot = |hash: u64| VideoFrameSlot {
            valid: true,
            low_entropy: false,
            hash,
        };
        let blank = VideoFrameSlot {
            valid: true,
            low_entropy: true,
            hash: 0,
        };
        let invalid = VideoFrameSlot::default();

        let a = VideoSignature {
            duration_secs: 20.0,
            slots: [slot(0x1111), slot(0x2222), slot(0x3333), slot(0x4444)],
        };
        // 3 matching slots + 1 slightly noisy slot -> matches
        let b = VideoSignature {
            duration_secs: 20.4,
            slots: [slot(0x1111), slot(0x2223), slot(0x3333), slot(0x4444)],
        };
        assert_eq!(video_pair_distance(a, b, 6), Some(0));

        // Only 1 surviving valid frame on a 20s clip -> insufficient evidence
        let sparse = VideoSignature {
            duration_secs: 20.0,
            slots: [slot(0x1111), invalid, invalid, invalid],
        };
        assert_eq!(video_pair_distance(a, sparse, 6), None);

        // All-blank videos do not false-match
        let dark = VideoSignature {
            duration_secs: 20.0,
            slots: [blank, blank, blank, blank],
        };
        assert_eq!(video_pair_distance(dark, dark, 6), None);
    }

    #[test]
    fn disk_cache_round_trips_and_invalidates_on_mtime_change() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("phash-cache.json");
        let file = dir.path().join("photo.jpg");
        let sig = ComputedSignature {
            signature: MediaSignature::Photo(PhotoSignature {
                hash: 0x0012_3456_789a_bcde,
                low_entropy: false,
            }),
            dimensions: Some((4000, 3000)),
        };
        let k1 = PhashCache::key(
            &file,
            1024,
            Some(UNIX_EPOCH + Duration::from_secs(10)),
            1,
            false,
        );
        let k2 = PhashCache::key(
            &file,
            1024,
            Some(UNIX_EPOCH + Duration::from_secs(11)),
            1,
            false,
        );
        assert_ne!(k1, k2);

        let mut cache = PhashCache::load(cache_path.clone());
        cache.insert(k1.clone(), sig);
        cache.save_if_dirty();

        let mut reloaded = PhashCache::load(cache_path);
        assert_eq!(reloaded.get(&k1), Some(sig));
        assert_eq!(reloaded.get(&k2), None);
    }

    #[test]
    fn real_video_fixture_extracts_valid_frames_without_eof_shift() {
        if !is_ffmpeg_available() {
            return;
        }
        let sample = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("test_images/video/sample.mp4");
        if !sample.exists() {
            return;
        }
        let entry = ImageEntry {
            path: sample,
            format: "MP4".into(),
            orientation: 1,
            video: true,
            date: None,
            metadata: std::sync::Arc::new(serde_json::json!({})),
            source: "EXIF",
            file_size: None,
            mtime_ns: None,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let computed = hash_video(&entry, None, &cancel).expect("sample.mp4 should hash");
        match computed.signature {
            MediaSignature::Video(v) => {
                let valid = v.slots.iter().filter(|s| s.valid).count();
                assert!(valid >= 1, "expected at least 1 valid frame slot");
            }
            _ => panic!("expected video signature"),
        }
    }
}
