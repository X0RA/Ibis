//! Pure-domain photo and video encoding, metadata preservation, and preset storage.
//! No Slint dependency lives in this module.

pub mod metadata;
pub mod photo;
pub mod presets;
pub mod video;

use crate::media::ImageEntry;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PhotoFormat {
    Jpeg,
    #[default]
    Webp,
    Avif,
    Jxl,
    Png,
}

impl PhotoFormat {
    pub fn from_index(index: i32) -> Self {
        match index {
            0 => Self::Jpeg,
            1 => Self::Webp,
            2 => Self::Avif,
            3 => Self::Jxl,
            4 => Self::Png,
            _ => Self::Webp,
        }
    }

    pub fn index(self) -> i32 {
        match self {
            Self::Jpeg => 0,
            Self::Webp => 1,
            Self::Avif => 2,
            Self::Jxl => 3,
            Self::Png => 4,
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
            Self::Avif => "avif",
            Self::Jxl => "jxl",
            Self::Png => "png",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Jpeg => "JPEG",
            Self::Webp => "WebP",
            Self::Avif => "AVIF",
            Self::Jxl => "JPEG XL",
            Self::Png => "PNG",
        }
    }

    /// Canonical `ImageEntry.format` string used by Ibis's metadata reader.
    pub fn canonical_format(self) -> &'static str {
        match self {
            Self::Jpeg => "JPEG",
            Self::Webp => "WEBP",
            Self::Avif => "AVIF",
            Self::Jxl => "JXL",
            Self::Png => "PNG",
        }
    }

    /// Fast codecs auto-update the compare preview on debounced control changes;
    /// slow codecs use the manual Test Convert button so slider dragging stays smooth.
    pub fn is_fast_preview(self) -> bool {
        matches!(self, Self::Jpeg | Self::Webp | Self::Png)
    }

    pub fn matches_entry(self, entry: &ImageEntry) -> bool {
        entry.format.eq_ignore_ascii_case(self.canonical_format())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SpeedPreset {
    Fast,
    #[default]
    Balanced,
    Best,
}

impl SpeedPreset {
    pub fn from_index(index: i32) -> Self {
        match index {
            0 => Self::Fast,
            1 => Self::Balanced,
            2 => Self::Best,
            _ => Self::Balanced,
        }
    }

    pub fn index(self) -> i32 {
        match self {
            Self::Fast => 0,
            Self::Balanced => 1,
            Self::Best => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum JpegSubsampling {
    #[default]
    S420,
    S422,
    S444,
}

impl JpegSubsampling {
    pub fn from_index(index: i32) -> Self {
        match index {
            0 => Self::S420,
            1 => Self::S422,
            2 => Self::S444,
            _ => Self::S420,
        }
    }

    pub fn index(self) -> i32 {
        match self {
            Self::S420 => 0,
            Self::S422 => 1,
            Self::S444 => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResizeMode {
    #[default]
    None,
    MaxLongEdge,
    Percent,
}

impl ResizeMode {
    pub fn from_index(index: i32) -> Self {
        match index {
            0 => Self::None,
            1 => Self::MaxLongEdge,
            2 => Self::Percent,
            _ => Self::None,
        }
    }

    pub fn index(self) -> i32 {
        match self {
            Self::None => 0,
            Self::MaxLongEdge => 1,
            Self::Percent => 2,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PhotoConfig {
    pub format: PhotoFormat,
    /// Unified quality scale 1..=100 (higher = better quality, larger file).
    pub quality: u8,
    pub speed: SpeedPreset,
    pub lossless: bool,
    pub jpeg_subsampling: JpegSubsampling,
    pub jpeg_progressive: bool,
    pub webp_sharp_yuv: bool,
    pub webp_method: Option<u8>,
    pub avif_speed: Option<u8>,
    pub jxl_effort: Option<u8>,
    /// When source is JPEG and no resize/rotation is requested, recompress the JPEG
    /// codestream bit-reversibly into JXL.
    pub jxl_lossless_jpeg: bool,
    pub png_level: Option<u8>,
    pub resize_mode: ResizeMode,
    pub resize_max_edge: u32,
    pub resize_percent: u8,
    pub bake_rotation: bool,
}

impl Default for PhotoConfig {
    fn default() -> Self {
        Self {
            format: PhotoFormat::Webp,
            quality: 82,
            speed: SpeedPreset::Balanced,
            lossless: false,
            jpeg_subsampling: JpegSubsampling::S420,
            jpeg_progressive: true,
            webp_sharp_yuv: true,
            webp_method: None,
            avif_speed: None,
            jxl_effort: None,
            jxl_lossless_jpeg: true,
            png_level: None,
            resize_mode: ResizeMode::None,
            resize_max_edge: 2048,
            resize_percent: 50,
            bake_rotation: true,
        }
    }
}

impl PhotoConfig {
    pub fn effective_webp_method(&self) -> u8 {
        self.webp_method
            .unwrap_or(match self.speed {
                SpeedPreset::Fast => 2,
                SpeedPreset::Balanced => 4,
                SpeedPreset::Best => 6,
            })
            .min(6)
    }

    pub fn effective_avif_speed(&self) -> u8 {
        self.avif_speed
            .unwrap_or(match self.speed {
                SpeedPreset::Fast => 8,
                SpeedPreset::Balanced => 6,
                SpeedPreset::Best => 4,
            })
            .clamp(1, 10)
    }

    pub fn effective_jxl_effort(&self) -> u8 {
        self.jxl_effort
            .unwrap_or(match self.speed {
                SpeedPreset::Fast => 4,
                SpeedPreset::Balanced => 7,
                SpeedPreset::Best => 9,
            })
            .clamp(1, 9)
    }

    pub fn effective_png_level(&self) -> u8 {
        self.png_level
            .unwrap_or(match self.speed {
                SpeedPreset::Fast => 1,
                SpeedPreset::Balanced => 2,
                SpeedPreset::Best => 4,
            })
            .min(6)
    }

    /// Official libjxl piecewise mapping from 0..=100 quality to Butteraugli distance.
    pub fn jxl_distance(&self) -> f32 {
        let q = f32::from(self.quality.clamp(1, 100));
        if q >= 100.0 {
            0.0
        } else if q >= 30.0 {
            0.1 + (100.0 - q) * 0.09
        } else {
            (53.0 / 3000.0) * q * q - (23.0 / 20.0) * q + 25.0
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VideoContainer {
    #[default]
    Mp4,
    Mkv,
    Webm,
    Mov,
}

impl VideoContainer {
    pub fn from_index(index: i32) -> Self {
        match index {
            0 => Self::Mp4,
            1 => Self::Mkv,
            2 => Self::Webm,
            3 => Self::Mov,
            _ => Self::Mp4,
        }
    }

    pub fn index(self) -> i32 {
        match self {
            Self::Mp4 => 0,
            Self::Mkv => 1,
            Self::Webm => 2,
            Self::Mov => 3,
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mkv => "mkv",
            Self::Webm => "webm",
            Self::Mov => "mov",
        }
    }

    pub fn ffmpeg_muxer(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mkv => "matroska",
            Self::Webm => "webm",
            Self::Mov => "mov",
        }
    }

    pub fn supports_exiftool_write(self) -> bool {
        matches!(self, Self::Mp4 | Self::Mov)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VideoCodec {
    #[default]
    H265,
    H264,
    Av1,
    Vp9,
}

impl VideoCodec {
    pub fn from_index(index: i32) -> Self {
        match index {
            0 => Self::H265,
            1 => Self::H264,
            2 => Self::Av1,
            3 => Self::Vp9,
            _ => Self::H265,
        }
    }

    pub fn index(self) -> i32 {
        match self {
            Self::H265 => 0,
            Self::H264 => 1,
            Self::Av1 => 2,
            Self::Vp9 => 3,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::H265 => "H.265 (HEVC)",
            Self::H264 => "H.264 (AVC)",
            Self::Av1 => "AV1",
            Self::Vp9 => "VP9",
        }
    }

    pub fn default_container(self) -> VideoContainer {
        match self {
            Self::Vp9 => VideoContainer::Webm,
            Self::H265 | Self::H264 | Self::Av1 => VideoContainer::Mp4,
        }
    }

    pub fn compatible_with_container(self, container: VideoContainer) -> bool {
        match container {
            VideoContainer::Webm => matches!(self, Self::Vp9 | Self::Av1),
            VideoContainer::Mov => matches!(self, Self::H264 | Self::H265),
            VideoContainer::Mp4 => matches!(self, Self::H264 | Self::H265 | Self::Av1),
            VideoContainer::Mkv => true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AudioMode {
    #[default]
    AutoCopy,
    Copy,
    Aac,
    Opus,
    Flac,
    Strip,
}

impl AudioMode {
    pub fn from_index(index: i32) -> Self {
        match index {
            0 => Self::AutoCopy,
            1 => Self::Copy,
            2 => Self::Aac,
            3 => Self::Opus,
            4 => Self::Flac,
            5 => Self::Strip,
            _ => Self::AutoCopy,
        }
    }

    pub fn index(self) -> i32 {
        match self {
            Self::AutoCopy => 0,
            Self::Copy => 1,
            Self::Aac => 2,
            Self::Opus => 3,
            Self::Flac => 4,
            Self::Strip => 5,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VideoResolutionCap {
    #[default]
    Original,
    Uhd4k,
    Qhd1440,
    Fhd1080,
    Hd720,
}

impl VideoResolutionCap {
    pub fn from_index(index: i32) -> Self {
        match index {
            0 => Self::Original,
            1 => Self::Uhd4k,
            2 => Self::Qhd1440,
            3 => Self::Fhd1080,
            4 => Self::Hd720,
            _ => Self::Original,
        }
    }

    pub fn index(self) -> i32 {
        match self {
            Self::Original => 0,
            Self::Uhd4k => 1,
            Self::Qhd1440 => 2,
            Self::Fhd1080 => 3,
            Self::Hd720 => 4,
        }
    }

    pub fn max_height(self) -> Option<u32> {
        match self {
            Self::Original => None,
            Self::Uhd4k => Some(2160),
            Self::Qhd1440 => Some(1440),
            Self::Fhd1080 => Some(1080),
            Self::Hd720 => Some(720),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VideoFpsCap {
    #[default]
    Original,
    Fps60,
    Fps30,
    Fps24,
}

impl VideoFpsCap {
    pub fn from_index(index: i32) -> Self {
        match index {
            0 => Self::Original,
            1 => Self::Fps60,
            2 => Self::Fps30,
            3 => Self::Fps24,
            _ => Self::Original,
        }
    }

    pub fn index(self) -> i32 {
        match self {
            Self::Original => 0,
            Self::Fps60 => 1,
            Self::Fps30 => 2,
            Self::Fps24 => 3,
        }
    }

    pub fn value(self) -> Option<u32> {
        match self {
            Self::Original => None,
            Self::Fps60 => Some(60),
            Self::Fps30 => Some(30),
            Self::Fps24 => Some(24),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoConfig {
    pub codec: VideoCodec,
    pub container: VideoContainer,
    /// Unified quality slider 1..=100 (higher = higher visual quality / lower CRF).
    pub quality: u8,
    pub speed: SpeedPreset,
    /// Optional explicit encoder name (e.g. "hevc_videotoolbox", "h264_nvenc"); empty = auto software.
    pub encoder: String,
    pub use_hardware: bool,
    /// When Some(kbps), use target bitrate instead of constant-quality CRF/CQ.
    pub target_bitrate_kbps: Option<u32>,
    pub ten_bit: bool,
    pub resolution_cap: VideoResolutionCap,
    pub fps_cap: VideoFpsCap,
    pub audio_mode: AudioMode,
    pub audio_bitrate_kbps: u16,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            codec: VideoCodec::H265,
            container: VideoContainer::Mp4,
            quality: 72,
            speed: SpeedPreset::Balanced,
            encoder: String::new(),
            use_hardware: false,
            target_bitrate_kbps: None,
            ten_bit: false,
            resolution_cap: VideoResolutionCap::Original,
            fps_cap: VideoFpsCap::Original,
            audio_mode: AudioMode::AutoCopy,
            audio_bitrate_kbps: 160,
        }
    }
}

impl VideoConfig {
    /// Maps 1..=100 quality (higher = better) to CRF for software codecs.
    pub fn mapped_crf(&self) -> u8 {
        let q = f32::from(self.quality.clamp(1, 100));
        match self.codec {
            VideoCodec::H264 => (36.0 - (q / 100.0) * 22.0).round().clamp(14.0, 38.0) as u8,
            VideoCodec::H265 => (38.0 - (q / 100.0) * 22.0).round().clamp(16.0, 40.0) as u8,
            VideoCodec::Av1 => (48.0 - (q / 100.0) * 28.0).round().clamp(18.0, 50.0) as u8,
            VideoCodec::Vp9 => (46.0 - (q / 100.0) * 26.0).round().clamp(18.0, 48.0) as u8,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutputMode {
    #[default]
    SaveToFolder,
    InPlaceTrash,
    InPlaceDelete,
}

impl OutputMode {
    pub fn from_index(index: i32) -> Self {
        match index {
            0 => Self::SaveToFolder,
            1 => Self::InPlaceTrash,
            2 => Self::InPlaceDelete,
            _ => Self::SaveToFolder,
        }
    }

    pub fn index(self) -> i32 {
        match self {
            Self::SaveToFolder => 0,
            Self::InPlaceTrash => 1,
            Self::InPlaceDelete => 2,
        }
    }

    pub fn is_in_place(self) -> bool {
        matches!(self, Self::InPlaceTrash | Self::InPlaceDelete)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PairConvertMode {
    #[default]
    JpegOnly,
    RawOnly,
    Both,
}

impl PairConvertMode {
    pub fn from_index(index: i32) -> Self {
        match index {
            0 => Self::JpegOnly,
            1 => Self::RawOnly,
            2 => Self::Both,
            _ => Self::JpegOnly,
        }
    }

    pub fn index(self) -> i32 {
        match self {
            Self::JpegOnly => 0,
            Self::RawOnly => 1,
            Self::Both => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CollisionPolicy {
    #[default]
    AutoRename,
    Skip,
    Ask,
}

impl CollisionPolicy {
    pub fn from_index(index: i32) -> Self {
        match index {
            0 => Self::AutoRename,
            1 => Self::Skip,
            2 => Self::Ask,
            _ => Self::AutoRename,
        }
    }

    pub fn index(self) -> i32 {
        match self {
            Self::AutoRename => 0,
            Self::Skip => 1,
            Self::Ask => 2,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputConfig {
    pub mode: OutputMode,
    pub destination: std::path::PathBuf,
    pub preserve_subfolders: bool,
    pub collision: CollisionPolicy,
    pub preserve_metadata: bool,
    pub skip_if_larger: bool,
    pub skip_same_format: bool,
    pub pair_mode: PairConvertMode,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            mode: OutputMode::SaveToFolder,
            destination: std::path::PathBuf::new(),
            preserve_subfolders: false,
            collision: CollisionPolicy::AutoRename,
            preserve_metadata: true,
            skip_if_larger: false,
            skip_same_format: false,
            pair_mode: PairConvertMode::JpegOnly,
        }
    }
}

/// Inspects an input photo for multi-frame/animated/Motion-Photo content that would
/// silently lose frames or embedded video under Ibis's single-frame decoder.
pub fn unsupported_photo_reason(entry: &ImageEntry) -> Option<String> {
    if entry.video {
        return None;
    }
    if entry.metadata.get("MotionPhoto").and_then(|v| v.as_i64()) == Some(1)
        || entry.metadata.get("MicroVideo").and_then(|v| v.as_i64()) == Some(1)
    {
        return Some("Motion Photo with embedded video (skipped to prevent losing video)".into());
    }
    if entry.format.eq_ignore_ascii_case("JPEG")
        && is_motion_photo_jpeg(&entry.path).unwrap_or(false)
    {
        return Some("Motion Photo with embedded video (skipped to prevent losing video)".into());
    }
    if matches!(
        entry.format.to_ascii_uppercase().as_str(),
        "HEIC" | "HEIF" | "HIF"
    ) && is_motion_photo_heic(&entry.path).unwrap_or(false)
    {
        return Some("Motion Photo with embedded video (skipped to prevent losing video)".into());
    }
    if entry.format.eq_ignore_ascii_case("GIF") && is_animated_gif(&entry.path).unwrap_or(false) {
        return Some("Animated GIF (skipped to prevent losing animation frames)".into());
    }
    if entry.format.eq_ignore_ascii_case("APNG")
        || (entry.format.eq_ignore_ascii_case("PNG")
            && is_animated_png(&entry.path).unwrap_or(false))
    {
        return Some("Animated PNG (APNG) (skipped to prevent losing animation frames)".into());
    }
    if entry.format.eq_ignore_ascii_case("WEBP") && is_animated_webp(&entry.path).unwrap_or(false) {
        return Some("Animated WebP (skipped to prevent losing animation frames)".into());
    }
    if entry.format.eq_ignore_ascii_case("TIFF") && is_multipage_tiff(&entry.path).unwrap_or(false)
    {
        return Some("Multi-page TIFF (skipped to prevent losing pages)".into());
    }
    if entry.format.eq_ignore_ascii_case("AVIF")
        && entry
            .metadata
            .get("MajorBrand")
            .and_then(|v| v.as_str())
            .is_some_and(|b| b.eq_ignore_ascii_case("avis"))
    {
        return Some("Animated AVIF sequence (skipped to prevent losing frames)".into());
    }
    None
}

/// Returns true if a non-RAW photo file has >8 bits per channel (e.g. 16-bit TIFF or PNG).
pub fn is_high_bit_depth_photo(path: &Path, format: &str) -> bool {
    if !matches!(
        format.to_ascii_uppercase().as_str(),
        "TIFF" | "TIF" | "PNG" | "EXR" | "HDR"
    ) {
        return false;
    }
    use image::ImageDecoder;
    let Ok(reader) = image::ImageReader::open(path) else {
        return false;
    };
    let Ok(reader) = reader.with_guessed_format() else {
        return false;
    };
    let Ok(decoder) = reader.into_decoder() else {
        return false;
    };
    matches!(
        decoder.color_type(),
        image::ColorType::L16
            | image::ColorType::La16
            | image::ColorType::Rgb16
            | image::ColorType::Rgba16
            | image::ColorType::Rgb32F
            | image::ColorType::Rgba32F
    )
}

fn has_positive_motion_photo_marker(slice: &[u8]) -> bool {
    contains_subslice(slice, b"MotionPhoto=\"1\"")
        || contains_subslice(slice, b"MotionPhoto='1'")
        || contains_subslice(slice, b"MotionPhoto>1<")
        || contains_subslice(slice, b"MicroVideo=\"1\"")
        || contains_subslice(slice, b"MicroVideo='1'")
        || contains_subslice(slice, b"MicroVideo>1<")
        || contains_subslice(slice, b"MotionPhoto_Data")
}

/// Reads up to `head_cap` bytes from the start and `tail_cap` bytes from the end of `file`.
fn read_head_and_tail(
    path: &Path,
    head_cap: usize,
    tail_cap: usize,
) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let head_len = (len as usize).min(head_cap);
    let mut head = vec![0u8; head_len];
    let mut got = 0;
    while got < head.len() {
        let n = file.read(&mut head[got..])?;
        if n == 0 {
            break;
        }
        got += n;
    }
    head.truncate(got);

    let mut tail = Vec::new();
    if len > head_cap as u64 {
        let start = len.saturating_sub(tail_cap as u64);
        if file.seek(SeekFrom::Start(start)).is_ok() {
            tail = vec![0u8; (len - start) as usize];
            let mut tgot = 0;
            while tgot < tail.len() {
                let n = file.read(&mut tail[tgot..])?;
                if n == 0 {
                    break;
                }
                tgot += n;
            }
            tail.truncate(tgot);
        }
    }
    Ok((head, tail))
}

/// Scans JPEG APP1 XMP headers (first 128 KiB) and trailing bytes (last 64 KiB) for
/// Google/Samsung MotionPhoto markers without false-positiving on `MotionPhoto="0"`.
fn is_motion_photo_jpeg(path: &Path) -> std::io::Result<bool> {
    let (head, tail) = read_head_and_tail(path, 128 * 1024, 64 * 1024)?;
    if !head.starts_with(&[0xFF, 0xD8]) {
        return Ok(false);
    }
    Ok(has_positive_motion_photo_marker(&head) || has_positive_motion_photo_marker(&tail))
}

/// Scans HEIC/HEIF headers and trailing bytes for Samsung Motion Photo (`mpvd` box or XMP).
fn is_motion_photo_heic(path: &Path) -> std::io::Result<bool> {
    let (head, tail) = read_head_and_tail(path, 128 * 1024, 64 * 1024)?;
    Ok(has_positive_motion_photo_marker(&head)
        || has_positive_motion_photo_marker(&tail)
        || contains_subslice(&head, b"mpvd")
        || contains_subslice(&tail, b"mpvd"))
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// Fast GIF block-level frame counter (does not decode pixel data).
fn is_animated_gif(path: &Path) -> std::io::Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let mut hdr = [0u8; 13];
    file.read_exact(&mut hdr)?;
    if !hdr.starts_with(b"GIF87a") && !hdr.starts_with(b"GIF89a") {
        return Ok(false);
    }
    if (hdr[10] & 0x80) != 0 {
        let gct_len = 3u64 * (1u64 << ((hdr[10] & 0x07) + 1));
        file.seek(SeekFrom::Current(gct_len as i64))?;
    }
    let mut frames = 0u32;
    let mut b = [0u8; 1];
    while file.read_exact(&mut b).is_ok() {
        match b[0] {
            0x3B => break,
            0x2C => {
                frames += 1;
                if frames >= 2 {
                    return Ok(true);
                }
                let mut desc = [0u8; 9];
                if file.read_exact(&mut desc).is_err() {
                    break;
                }
                if (desc[8] & 0x80) != 0 {
                    let lct_len = 3u64 * (1u64 << ((desc[8] & 0x07) + 1));
                    if file.seek(SeekFrom::Current(lct_len as i64)).is_err() {
                        break;
                    }
                }
                if file.seek(SeekFrom::Current(1)).is_err() {
                    break;
                }
                skip_gif_subblocks(&mut file)?;
            }
            0x21 => {
                if file.seek(SeekFrom::Current(1)).is_err() {
                    break;
                }
                skip_gif_subblocks(&mut file)?;
            }
            _ => break,
        }
    }
    Ok(false)
}

fn skip_gif_subblocks(file: &mut std::fs::File) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut len = [0u8; 1];
    loop {
        if file.read_exact(&mut len).is_err() || len[0] == 0 {
            return Ok(());
        }
        file.seek(SeekFrom::Current(i64::from(len[0])))?;
    }
}

/// Checks for the APNG `acTL` chunk appearing before `IDAT`.
fn is_animated_png(path: &Path) -> std::io::Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let mut sig = [0u8; 8];
    file.read_exact(&mut sig)?;
    if sig != [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Ok(false);
    }
    let mut chunk_hdr = [0u8; 8];
    for _ in 0..64 {
        if file.read_exact(&mut chunk_hdr).is_err() {
            break;
        }
        let len = u32::from_be_bytes([chunk_hdr[0], chunk_hdr[1], chunk_hdr[2], chunk_hdr[3]]);
        let kind = &chunk_hdr[4..8];
        if kind == b"acTL" {
            return Ok(true);
        }
        if kind == b"IDAT" || kind == b"IEND" {
            return Ok(false);
        }
        file.seek(SeekFrom::Current(i64::from(len) + 4))?;
    }
    Ok(false)
}

/// Checks classic TIFF IFD chain for > 1 page without decoding pixels.
fn is_multipage_tiff(path: &Path) -> std::io::Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let mut hdr = [0u8; 8];
    file.read_exact(&mut hdr)?;
    let le = match &hdr[0..4] {
        [b'I', b'I', 0x2A, 0x00] => true,
        [b'M', b'M', 0x00, 0x2A] => false,
        _ => return Ok(false),
    };
    let read_u16 = |b: [u8; 2]| {
        if le {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        }
    };
    let read_u32 = |b: [u8; 4]| {
        if le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        }
    };

    let first_ifd = read_u32([hdr[4], hdr[5], hdr[6], hdr[7]]);
    if first_ifd == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::Start(u64::from(first_ifd)))?;
    let mut cnt = [0u8; 2];
    file.read_exact(&mut cnt)?;
    let entries = u64::from(read_u16(cnt));
    file.seek(SeekFrom::Current((entries * 12) as i64))?;
    let mut next_ifd = [0u8; 4];
    file.read_exact(&mut next_ifd)?;
    Ok(read_u32(next_ifd) != 0)
}

fn is_animated_webp(path: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut buf = [0u8; 64];
    let n = file.read(&mut buf)?;
    if n < 30 || &buf[0..4] != b"RIFF" || &buf[8..12] != b"WEBP" {
        return Ok(false);
    }
    // VP8X extended header flags byte at offset 20, bit 1 (0x02) = animation.
    if &buf[12..16] == b"VP8X" {
        return Ok((buf[20] & 0x02) != 0);
    }
    Ok(false)
}

/// Format bytes cleanly as `1.4 MB`, `512 KB`, etc.
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Format signed size delta string like `−72.4% (8.1 MB saved)` or `+4.2% (larger)`.
pub fn format_savings(original: u64, converted: u64) -> String {
    if original == 0 {
        return format_bytes(converted);
    }
    if converted <= original {
        let saved = original - converted;
        let pct = (saved as f64 / original as f64) * 100.0;
        format!("−{pct:.1}% ({} saved)", format_bytes(saved))
    } else {
        let extra = converted - original;
        let pct = (extra as f64 / original as f64) * 100.0;
        format!("+{pct:.1}% (+{} larger)", format_bytes(extra))
    }
}
