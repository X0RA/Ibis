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
        let rank = match (name, group) {
            ("Rating", "XMP-xmp") => 0,
            ("FileType" | "MIMEType", "File") => 0,
            ("FileSize", "System") => 0,
            ("SubSecDateTimeOriginal" | "SubSecCreateDate", "Composite") => 0,
            (_, "ExifIFD") => 1,
            (_, "IFD0") => 2,
            (_, "GPS") => 3,
            (_, "File" | "System") => 4,
            (_, "QuickTime") => 5,
            (_, "XMP-exif" | "XMP-tiff" | "XMP-aux" | "XMP-xmp") => 6,
            (_, "Composite") => 7,
            _ => 8,
        };
        let entry = selected
            .entry(name.to_owned())
            .or_insert((rank, value.clone()));
        if rank < entry.0 {
            *entry = (rank, value.clone());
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
    for (name, (_, value)) in selected {
        tags.insert(name, value);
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
    use super::normalize;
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
}
