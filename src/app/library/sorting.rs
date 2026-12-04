use crate::media::ImageEntry;
use std::cmp::Ordering;

// Indices are shared with the sort menu and list headers in library.slint.
#[derive(Clone, Copy, Default)]
pub enum Column {
    Name,
    #[default]
    Date,
    Modified,
    Added,
    Type,
    Size,
    Rating,
    Folder,
    Resolution,
    Source,
    Duration,
    Camera,
    Lens,
    FocalLength,
    Iso,
    Aperture,
    Shutter,
}
impl Column {
    pub fn from_index(index: i32) -> Option<Self> {
        Some(match index {
            0 => Self::Name,
            1 => Self::Date,
            2 => Self::Modified,
            3 => Self::Added,
            4 => Self::Type,
            5 => Self::Size,
            6 => Self::Rating,
            7 => Self::Folder,
            8 => Self::Resolution,
            9 => Self::Source,
            10 => Self::Duration,
            11 => Self::Camera,
            12 => Self::Lens,
            13 => Self::FocalLength,
            14 => Self::Iso,
            15 => Self::Aperture,
            16 => Self::Shutter,
            _ => return None,
        })
    }
    pub fn index(self) -> i32 {
        self as i32
    }
}

enum Key {
    Text(String),
    Name(String),
    Number(f64),
    Integer(i128),
}
impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Key {}
impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
            (Self::Name(a), Self::Name(b)) => natural_cmp(a, b),
            (Self::Number(a), Self::Number(b)) => a.total_cmp(b),
            (Self::Integer(a), Self::Integer(b)) => a.cmp(b),
            _ => unreachable!("a sort uses a single key type"),
        }
    }
}

// Compare digit runs by magnitude without parsing into a bounded integer.
fn natural_cmp(mut a: &str, mut b: &str) -> Ordering {
    while !a.is_empty() && !b.is_empty() {
        if a.as_bytes()[0].is_ascii_digit() && b.as_bytes()[0].is_ascii_digit() {
            let an = a.bytes().take_while(u8::is_ascii_digit).count();
            let bn = b.bytes().take_while(u8::is_ascii_digit).count();
            let ad = a[..an].trim_start_matches('0');
            let bd = b[..bn].trim_start_matches('0');
            let order = ad.len().cmp(&bd.len()).then_with(|| ad.cmp(bd));
            if order != Ordering::Equal {
                return order;
            }
            a = &a[an..];
            b = &b[bn..];
        } else {
            let ac = a.chars().next().unwrap();
            let bc = b.chars().next().unwrap();
            let order = ac.cmp(&bc);
            if order != Ordering::Equal {
                return order;
            }
            a = &a[ac.len_utf8()..];
            b = &b[bc.len_utf8()..];
        }
    }
    a.len().cmp(&b.len())
}

fn text(value: String) -> Option<Key> {
    let value = value.trim().to_lowercase();
    (!value.is_empty()).then_some(Key::Text(value))
}
fn number(entry: &ImageEntry, tag: &str) -> Option<f64> {
    let value = &entry.metadata[tag];
    let n = value.as_f64().or_else(|| {
        let value = value.as_str()?.split_whitespace().next()?;
        if let Some((a, b)) = value.split_once('/') {
            Some(a.trim().parse::<f64>().ok()? / b.trim().parse::<f64>().ok()?)
        } else {
            value.parse().ok()
        }
    })?;
    (n.is_finite() && n >= 0.).then_some(n + 0.)
}

pub fn sort_by_optional<T: Ord>(
    entries: &mut [ImageEntry],
    descending: bool,
    mut key: impl FnMut(&ImageEntry) -> Option<T>,
) {
    // Cache expensive metadata/filesystem lookups once per entry. Ties always use path.
    if descending {
        entries.sort_by_cached_key(|e| {
            let k = key(e);
            (k.is_none(), k.map(std::cmp::Reverse), e.path.clone())
        });
    } else {
        entries.sort_by_cached_key(|e| {
            let k = key(e);
            (k.is_none(), k, e.path.clone())
        });
    }
}

pub fn sort(entries: &mut [ImageEntry], column: Column, descending: bool) {
    sort_by_optional(entries, descending, |e| {
        match column {
            Column::Name => Some(Key::Name(
                e.path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_lowercase(),
            )),
            Column::Date => e.date.map(|d| {
                Key::Integer(
                    i128::from(d.timestamp()) * 1_000_000_000
                        + i128::from(d.timestamp_subsec_nanos()),
                )
            }),
            Column::Modified => e
                .mtime_ns
                .or_else(|| {
                    let meta = std::fs::metadata(&e.path).ok()?;
                    crate::media::mtime_nanos(&meta)
                })
                .map(Key::Integer),
            Column::Type => text(e.format.clone()),
            Column::Size => e
                .file_size
                .or_else(|| std::fs::metadata(&e.path).ok().map(|m| m.len()))
                .map(|n| Key::Integer(i128::from(n))),
            Column::Folder => text(e.path.parent()?.to_string_lossy().into_owned()),
            Column::Resolution => {
                let pixels = number(e, "ImageWidth")? * number(e, "ImageHeight")?;
                (pixels.is_finite() && pixels > 0.).then_some(Key::Number(pixels))
            }
            Column::Source => (e.source != "Unknown").then(|| Key::Text(e.source.to_lowercase())),
            Column::Duration => e
                .video
                .then(|| number(e, "Duration"))
                .flatten()
                .map(Key::Number),
            Column::Camera => text(
                ["Make", "Model"]
                    .iter()
                    .filter_map(|tag| e.metadata[tag].as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            Column::Lens => ["LensModel", "LensID", "Lens"]
                .iter()
                .find_map(|tag| e.metadata[tag].as_str().and_then(|v| text(v.to_owned()))),
            Column::FocalLength => number(e, "FocalLength").map(Key::Number),
            Column::Iso => number(e, "ISO").map(Key::Number),
            Column::Aperture => number(e, "FNumber").map(Key::Number),
            Column::Shutter => number(e, "ExposureTime").map(Key::Number),
            // App records are sorted by features::sort_entries.
            Column::Added | Column::Rating => None,
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entry(name: &str, format: &str, seconds: Option<i64>, source: &'static str) -> ImageEntry {
        ImageEntry {
            metadata: Default::default(),
            path: name.into(),
            format: format.into(),
            date: seconds.and_then(|v| chrono::DateTime::from_timestamp(v, 0)),
            source,
            orientation: 1,
            video: false,
            file_size: None,
            mtime_ns: None,
        }
    }
    #[test]
    fn sorts_all_columns_in_both_directions_and_keeps_unknown_dates_last() {
        let original = vec![
            entry("z.jpg", "JPEG", Some(10), "EXIF capture date"),
            entry("A.png", "PNG", Some(20), "File timestamp"),
            entry("b.bmp", "BMP", None, "Unknown"),
        ];
        for (column, ascending, descending) in [
            (
                Column::Type,
                ["b.bmp", "z.jpg", "A.png"],
                ["A.png", "z.jpg", "b.bmp"],
            ),
            (
                Column::Name,
                ["A.png", "b.bmp", "z.jpg"],
                ["z.jpg", "b.bmp", "A.png"],
            ),
            (
                Column::Date,
                ["z.jpg", "A.png", "b.bmp"],
                ["A.png", "z.jpg", "b.bmp"],
            ),
            (
                Column::Source,
                ["z.jpg", "A.png", "b.bmp"],
                ["A.png", "z.jpg", "b.bmp"],
            ),
        ] {
            for (reverse, expected) in [(false, ascending), (true, descending)] {
                let mut entries = original.clone();
                sort(&mut entries, column, reverse);
                assert_eq!(
                    entries
                        .iter()
                        .map(|e| e.path.to_str().unwrap())
                        .collect::<Vec<_>>(),
                    expected
                );
            }
        }
    }
    #[test]
    fn natural_names_handle_case_unicode_zero_padding_and_large_numbers() {
        let names = [
            "photo10.jpg",
            "PHOTO2.jpg",
            "photo001.jpg",
            "photo99999999999999999999999999.jpg",
            "é2.jpg",
            "é10.jpg",
        ];
        let mut entries: Vec<_> = names
            .iter()
            .map(|n| entry(n, "JPEG", None, "Unknown"))
            .collect();
        sort(&mut entries, Column::Name, false);
        let actual: Vec<_> = entries.iter().map(|e| e.path.to_str().unwrap()).collect();
        assert_eq!(
            actual,
            [
                "photo001.jpg",
                "PHOTO2.jpg",
                "photo10.jpg",
                "photo99999999999999999999999999.jpg",
                "é2.jpg",
                "é10.jpg"
            ]
        );
        assert_eq!(natural_cmp("a0002", "a2"), Ordering::Equal);
    }

    #[test]
    fn metadata_sorts_are_numeric_and_missing_values_stay_last() {
        for (column, tag, low, high) in [
            (Column::FocalLength, "FocalLength", "9.0 mm", "100.0 mm"),
            (Column::Iso, "ISO", "80", "1000"),
            (Column::Aperture, "FNumber", "2.8", "11"),
            (Column::Shutter, "ExposureTime", "1/1000", "1/20"),
            (Column::Duration, "Duration", "9.5", "60"),
        ] {
            let mut low_entry = entry("low", "JPEG", None, "Unknown");
            low_entry.video = true;
            low_entry.metadata = std::sync::Arc::new(serde_json::json!({tag:low}));
            let mut high_entry = low_entry.clone();
            high_entry.path = "high".into();
            high_entry.metadata = std::sync::Arc::new(serde_json::json!({tag:high}));
            let missing = entry("missing", "JPEG", None, "Unknown");
            for descending in [false, true] {
                let mut entries = vec![missing.clone(), high_entry.clone(), low_entry.clone()];
                sort(&mut entries, column, descending);
                assert_eq!(
                    entries[0].path.to_str().unwrap(),
                    if descending { "high" } else { "low" }
                );
                assert_eq!(entries[2].path.to_str().unwrap(), "missing");
            }
        }
        let mut e = entry("bad", "JPEG", None, "Unknown");
        for invalid in ["NaN", "inf", "-5", "1/0", "unknown"] {
            e.metadata = std::sync::Arc::new(serde_json::json!({"ExposureTime":invalid}));
            assert!(number(&e, "ExposureTime").is_none());
        }
    }

    #[test]
    fn resolution_uses_pixel_count_and_lens_falls_back_to_available_tag() {
        let mut small = entry("small", "JPEG", None, "Unknown");
        small.metadata = std::sync::Arc::new(serde_json::json!({
            "ImageWidth": 4000,
            "ImageHeight": 1000,
            "LensID": "A lens"
        }));
        let mut large = entry("large", "JPEG", None, "Unknown");
        large.metadata = std::sync::Arc::new(serde_json::json!({
            "ImageWidth": 3000,
            "ImageHeight": 2000,
            "LensModel": "Z lens"
        }));
        let missing = entry("missing", "JPEG", None, "Unknown");
        for column in [Column::Resolution, Column::Lens] {
            for descending in [false, true] {
                let mut entries = vec![missing.clone(), large.clone(), small.clone()];
                sort(&mut entries, column, descending);
                assert_eq!(
                    entries[0].path.to_str().unwrap(),
                    if descending { "large" } else { "small" }
                );
                assert_eq!(entries[2].path.to_str().unwrap(), "missing");
            }
        }
    }

    #[test]
    fn filesystem_sorts_use_current_size_and_modified_time() {
        let dir = tempfile::tempdir().unwrap();
        let mut entries = Vec::new();
        for (name, bytes, time) in [("small", 2, 100), ("large", 10, 200)] {
            let path = dir.path().join(name);
            std::fs::write(&path, vec![0; bytes]).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(
                    std::fs::FileTimes::new()
                        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(time)),
                )
                .unwrap();
            let mut e = entry(name, "JPEG", None, "Unknown");
            e.path = path;
            entries.push(e);
        }
        let mut missing = entry("missing", "JPEG", None, "Unknown");
        missing.path = dir.path().join("missing");
        entries.push(missing);
        for column in [Column::Size, Column::Modified] {
            for descending in [false, true] {
                let mut entries = entries.clone();
                sort(&mut entries, column, descending);
                assert_eq!(
                    entries[0].path.file_name().unwrap(),
                    if descending { "large" } else { "small" }
                );
                assert_eq!(entries[2].path.file_name().unwrap(), "missing");
            }
        }
    }
}
