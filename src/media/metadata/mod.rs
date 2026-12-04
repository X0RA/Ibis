pub mod exiftool;
pub mod exiv2;
pub mod rust_reader;

use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use serde_json::Value;

pub use exiftool::write_rating;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum ExifDecoder {
    /// Try exiftool-rs first and retry extraction errors with ExifTool
    #[default]
    Auto,
    /// Use only the in-process Rust reader, without fallback
    #[value(name = "exiftool-rs")]
    Rust,
    /// Use only the external ExifTool executable
    Exiftool,
    /// Use only Exiv2 installed on PATH (limited format/metadata coverage)
    Exiv2,
}

/// Both readers retain groups; select app-facing values by source, never by
/// alphabetical group order. Standard EXIF wins over camera maker notes and XMP
/// copies, except ratings, which are explicitly stored in XMP by Ibis.
pub fn normalize(record: &mut Value) {
    let Some(tags) = record.as_object_mut() else {
        return;
    };
    let mut selected: std::collections::BTreeMap<String, (usize, Value)> = Default::default();
    for (key, value) in tags.iter() {
        let Some((group, name)) = key.split_once(':') else {
            continue;
        };
        let is_empty_str = value.as_str().is_some_and(|s| s.trim().is_empty());
        if is_empty_str
            && matches!(
                name,
                "CompressorID"
                    | "CompressorName"
                    | "VideoCodecID"
                    | "VideoCodec"
                    | "VideoEncoding"
                    | "CodecID"
            )
        {
            continue;
        }
        // In Matroska/WebM, audio and subtitle tracks also emit `TrackN:CodecID`
        // (e.g. `A_OPUS`, `S_TEXT/UTF8`). Skip non-video track IDs so an audio-first
        // container never shadows the video track's `V_*` codec.
        if name == "CodecID" && value.as_str().is_some_and(is_non_video_codec_id) {
            continue;
        }
        let rank = match (name, group) {
            ("Rating", "XMP-xmp") => 0,
            ("FileType" | "MIMEType", "File") => 0,
            ("FileSize", "System") => 0,
            ("SubSecDateTimeOriginal" | "SubSecCreateDate", "Composite") => 0,
            ("CodecID", _)
                if value
                    .as_str()
                    .is_some_and(|s| s.trim().to_ascii_uppercase().starts_with("V_")) =>
            {
                0
            }
            (_, "ExifIFD") => 1,
            (_, "IFD0") => 2,
            (_, "GPS") => 3,
            (_, "File" | "System") => 4,
            (_, "QuickTime") => 5,
            (_, "XMP-exif" | "XMP-tiff" | "XMP-aux" | "XMP-xmp") => 6,
            (_, "Composite") => 7,
            _ => 8,
        };
        match selected.entry(name.to_owned()) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert((rank, value.clone()));
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                if rank < slot.get().0 {
                    slot.insert((rank, value.clone()));
                }
            }
        }
    }
    // Choose a complete width/height pair from the largest native image, so a
    // thumbnail IFD cannot supply one or both dimensions. XMP/composite sizes
    // are fallback candidates only when the file has no native dimension pair.
    let dimensions = tags
        .iter()
        .filter_map(|(key, width)| {
            let group = key.strip_suffix(":ImageWidth")?;
            let height = tags.get(&format!("{group}:ImageHeight"))?;
            let area = width.as_f64()? * height.as_f64()?;
            (area.is_finite() && area > 0.).then_some((
                !group.starts_with("XMP-") && group != "Composite",
                area,
                width.clone(),
                height.clone(),
            ))
        })
        .max_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    // Drop redundant group-prefixed keys after resolving precedence, keeping only
    // explicit group-scoped keys and multi-track video codec keys read downstream.
    tags.retain(|key, _| {
        let Some((_, suffix)) = key.split_once(':') else {
            return true;
        };
        matches!(
            key.as_str(),
            "IFD0:Compression" | "SubIFD:Compression" | "XMP-xmp:Rating"
        ) || matches!(
            suffix,
            "CompressorID"
                | "CompressorName"
                | "VideoCodecID"
                | "VideoCodec"
                | "VideoEncoding"
                | "CodecID"
        )
    });
    for (name, (_, value)) in selected {
        tags.insert(name, value);
    }
    if let Some(brands) = tags.get("CompatibleBrands").cloned() {
        let normalized = match brands {
            Value::Array(items) => {
                let parts: Vec<&str> = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                Some(parts.join(", "))
            }
            Value::String(s) => {
                let parts: Vec<&str> = s
                    .split(',')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .collect();
                Some(parts.join(", "))
            }
            _ => None,
        };
        if let Some(text) = normalized {
            tags.insert("CompatibleBrands".into(), Value::String(text));
        }
    }
    if let Some((_, _, width, height)) = dimensions {
        tags.insert("ImageWidth".into(), width);
        tags.insert("ImageHeight".into(), height);
    }
    // Older external ExifTool versions classify the AVIF sequence brand as
    // generic MP4. The container brand identifies it without trusting a suffix.
    if matches!(
        tags.get("MajorBrand").and_then(Value::as_str),
        Some("avif" | "avis")
    ) {
        tags.insert("FileType".into(), Value::String("AVIF".into()));
        tags.insert("MIMEType".into(), Value::String("image/avif".into()));
    }
    // Newer ExifTool and exiftool-rs append "(lossless)" to WebP file types
    // (e.g. "Extended WEBP (lossless)"), whereas older ExifTool versions emit
    // "Extended WEBP" or "WEBP". Normalize all WebP labels to "WEBP" so both
    // readers and Exiv2 agree across ExifTool versions.
    if tags.get("MIMEType").and_then(Value::as_str) == Some("image/webp")
        || tags
            .get("FileType")
            .and_then(Value::as_str)
            .is_some_and(|ft| {
                ft == "WEBP" || ft.starts_with("WEBP ") || ft.starts_with("Extended WEBP")
            })
    {
        tags.insert("FileType".into(), Value::String("WEBP".into()));
    }
}

fn is_non_video_codec_id(raw: &str) -> bool {
    let upper = raw.trim().to_ascii_uppercase();
    upper.starts_with("A_") || upper.starts_with("S_") || upper.starts_with("B_")
}

fn video_codec_candidates(record: &Value) -> Vec<String> {
    const VIDEO_KEYS: &[&str] = &[
        "CompressorID",
        "VideoCodecID",
        "VideoCodec",
        "VideoEncoding",
        "CodecID",
        "CompressorName",
    ];
    let mut out = Vec::new();
    let mut push = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.is_empty() || is_non_video_codec_id(trimmed) {
            return;
        }
        if !out.iter().any(|existing: &String| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    };
    for key in VIDEO_KEYS {
        if let Some(raw) = record[key].as_str() {
            push(raw);
        }
        if let Some(map) = record.as_object() {
            let suffix = format!(":{key}");
            for (k, v) in map {
                if k.ends_with(&suffix)
                    && let Some(raw) = v.as_str()
                {
                    push(raw);
                }
            }
        }
    }
    out
}

pub fn codec_label(record: &Value, format: &str, video: bool) -> String {
    if video {
        let candidates = video_codec_candidates(record);
        for raw in &candidates {
            if let Some(known) = normalize_video_codec(raw) {
                return known.to_string();
            }
        }
        if let Some(brands) = record["CompatibleBrands"].as_str() {
            for brand in brands.split(',').map(str::trim) {
                if let Some(known) = normalize_video_codec(brand) {
                    return known.to_string();
                }
            }
        }
        if let Some(first) = candidates.into_iter().next() {
            return first;
        }
        return String::new();
    }

    let upper = format.trim().to_ascii_uppercase();
    match upper.as_str() {
        "HEIC" | "HEIF" => {
            if has_brand(record, &["avif", "avis"]) {
                "AV1".into()
            } else {
                "HEVC (H.265)".into()
            }
        }
        "AVIF" => "AV1".into(),
        "JPEG" | "JPG" => "JPEG".into(),
        "JXL" => "JPEG XL".into(),
        "JP2" | "J2K" | "J2C" => "JPEG 2000".into(),
        "JXR" => "JPEG XR".into(),
        "WEBP" => "WebP".into(),
        "PNG" | "APNG" => "PNG".into(),
        "GIF" => "GIF".into(),
        "BMP" => "BMP".into(),
        "TIFF" | "TIF" => {
            let comp = record["IFD0:Compression"]
                .as_str()
                .or_else(|| record["Compression"].as_str())
                .unwrap_or("")
                .trim();
            match normalize_photo_compression(comp) {
                Some(kind) => format!("TIFF ({kind})"),
                None => "TIFF".into(),
            }
        }
        "DNG" => {
            let comp = record["SubIFD:Compression"]
                .as_str()
                .or_else(|| record["IFD0:Compression"].as_str())
                .or_else(|| record["Compression"].as_str())
                .unwrap_or("")
                .trim();
            match normalize_photo_compression(comp) {
                Some(kind) => format!("DNG ({kind})"),
                None => "DNG".into(),
            }
        }
        "" => String::new(),
        _ => format.trim().to_string(),
    }
}

fn has_brand(record: &Value, needles: &[&str]) -> bool {
    if let Some(major) = record["MajorBrand"].as_str() {
        let lower = major.trim().to_ascii_lowercase();
        if needles.iter().any(|n| lower == *n) {
            return true;
        }
    }
    if let Some(brands) = record["CompatibleBrands"].as_str() {
        for brand in brands.split(',').map(|b| b.trim().to_ascii_lowercase()) {
            if needles.iter().any(|n| brand == *n) {
                return true;
            }
        }
    }
    false
}

fn normalize_photo_compression(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("jpeg xl") || lower == "jxl" {
        Some("JPEG XL")
    } else if lower.contains("lossy jpeg") {
        Some("Lossy JPEG")
    } else if lower.contains("jpeg") {
        Some("JPEG")
    } else if lower.contains("lzw") {
        Some("LZW")
    } else if lower.contains("deflate") || lower.contains("zip") {
        Some("Deflate")
    } else if lower.contains("packbits") {
        Some("PackBits")
    } else if lower.contains("uncompressed") {
        Some("Uncompressed")
    } else {
        None
    }
}

fn normalize_video_codec(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if matches!(
        lower.as_str(),
        "avc1" | "avc2" | "avc3" | "avc4" | "avc" | "h264" | "h.264" | "x264" | "v_mpeg4/iso/avc"
    ) || lower.contains("libx264")
        || lower.contains("h.264")
        || lower.contains("h264")
        || lower.contains("avc coding")
        || lower.contains("mpeg4/iso/avc")
    {
        return Some("H.264");
    }
    if matches!(
        lower.as_str(),
        "hvc1" | "hev1" | "hevc" | "h265" | "h.265" | "x265" | "v_mpegh/iso/hevc"
    ) || lower.contains("libx265")
        || lower.contains("h.265")
        || lower.contains("h265")
        || lower.contains("hevc")
    {
        return Some("HEVC (H.265)");
    }
    if matches!(lower.as_str(), "av01" | "av1" | "v_av1")
        || lower.contains("libaom")
        || lower.contains("svtav1")
        || lower.contains("rav1e")
        || lower.contains("av01")
    {
        return Some("AV1");
    }
    if matches!(lower.as_str(), "vp09" | "vp9" | "vp90" | "v_vp9") || lower.contains("vp9") {
        return Some("VP9");
    }
    if matches!(lower.as_str(), "vp08" | "vp8" | "vp80" | "v_vp8") || lower.contains("vp8") {
        return Some("VP8");
    }
    if matches!(
        lower.as_str(),
        "apch" | "apcn" | "apcs" | "apco" | "ap4h" | "ap4x" | "v_prores"
    ) || lower.contains("prores")
    {
        return Some("ProRes");
    }
    if matches!(lower.as_str(), "avdn" | "dnxhd" | "dnxhr")
        || lower.contains("dnxhd")
        || lower.contains("dnxhr")
    {
        return Some("DNxHD / DNxHR");
    }
    if matches!(
        lower.as_str(),
        "mjpa" | "mjpb" | "mjpg" | "dmb1" | "jpeg" | "v_mjpeg"
    ) || lower.contains("mjpeg")
        || lower.contains("motion jpeg")
    {
        return Some("MJPEG");
    }
    if matches!(
        lower.as_str(),
        "mp4v" | "fmp4" | "xvid" | "divx" | "dx50" | "v_mpeg4/iso/sp" | "v_mpeg4/iso/asp"
    ) || lower.contains("mpeg-4")
        || lower.contains("mpeg4")
    {
        return Some("MPEG-4");
    }
    if matches!(
        lower.as_str(),
        "mp2v" | "mpg2" | "mpeg" | "m2v1" | "v_mpeg2"
    ) || lower.contains("mpeg-2")
        || lower.contains("mpeg2")
    {
        return Some("MPEG-2");
    }
    if matches!(lower.as_str(), "mpg1" | "v_mpeg1")
        || lower.contains("mpeg-1")
        || lower.contains("mpeg1")
    {
        return Some("MPEG-1");
    }
    if matches!(
        lower.as_str(),
        "dvc" | "dvcp" | "dvpp" | "dvhp" | "dvsd" | "dv5n" | "dv5p"
    ) {
        return Some("DV");
    }
    if matches!(lower.as_str(), "theo" | "v_theora") || lower.contains("theora") {
        return Some("Theora");
    }
    if matches!(lower.as_str(), "vp6" | "vp6f" | "vp6a") {
        return Some("VP6");
    }
    if matches!(lower.as_str(), "wmv1" | "wmv2" | "wmv3" | "wvc1" | "vc-1") {
        return Some("VC-1 / WMV");
    }
    None
}

pub fn capture_date(record: &Value) -> Option<(DateTime<Utc>, &'static str)> {
    for (tag, offset, source) in [
        (
            "SubSecDateTimeOriginal",
            "OffsetTimeOriginal",
            "EXIF capture date",
        ),
        (
            "DateTimeOriginal",
            "OffsetTimeOriginal",
            "EXIF capture date",
        ),
        (
            "SubSecCreateDate",
            "OffsetTimeDigitized",
            "EXIF digitized date",
        ),
        ("CreateDate", "OffsetTimeDigitized", "EXIF digitized date"),
    ] {
        if let Some(text) = record[tag].as_str()
            && let Some(date) = parse_date(text, record[offset].as_str())
        {
            return Some((date, source));
        }
    }
    None
}

pub fn parse_date(text: &str, offset: Option<&str>) -> Option<DateTime<Utc>> {
    if let Ok(date) = DateTime::parse_from_str(text, "%Y:%m:%d %H:%M:%S%.f%:z") {
        return Some(date.with_timezone(&Utc));
    }
    if let Some(offset) = offset
        && let Ok(date) =
            DateTime::parse_from_str(&format!("{text}{offset}"), "%Y:%m:%d %H:%M:%S%.f%:z")
    {
        return Some(date.with_timezone(&Utc));
    }
    let naive = NaiveDateTime::parse_from_str(text, "%Y:%m:%d %H:%M:%S%.f").ok()?;
    // Camera dates often omit a time zone. Interpret these in the desktop's local
    // zone; use the first occurrence for ambiguous DST times and UTC for gaps.
    Some(
        Local
            .from_local_datetime(&naive)
            .earliest()
            .map(|date| date.with_timezone(&Utc))
            .unwrap_or_else(|| naive.and_utc()),
    )
}

#[cfg(test)]
mod tests {
    use super::{codec_label, normalize};
    use serde_json::json;

    #[test]
    fn normalizes_webp_file_type_variants_across_exiftool_versions() {
        for label in [
            "WEBP",
            "WEBP (lossless)",
            "Extended WEBP",
            "Extended WEBP (lossless)",
        ] {
            let mut record = json!({
                "File:FileType": label,
                "File:MIMEType": "image/webp"
            });
            normalize(&mut record);
            assert_eq!(record["FileType"], "WEBP", "label: {label}");
        }
    }

    #[test]
    fn audio_first_matroska_selects_video_codec_over_audio_track() {
        let mut record = json!({
            "File:FileType": "WEBM",
            "File:MIMEType": "video/webm",
            "Track1:CodecID": "A_OPUS",
            "Track2:CodecID": "V_VP9"
        });
        normalize(&mut record);
        assert_eq!(record["CodecID"], "V_VP9");
        assert_eq!(codec_label(&record, "WEBM", true), "VP9");
    }
}
