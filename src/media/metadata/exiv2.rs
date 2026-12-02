//! Optional system Exiv2 CLI adapter. Never invokes either ExifTool reader.
use serde_json::{Map, Value, json};
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn command() -> Command {
    // Deliberately use PATH, including on Windows; Exiv2 is not bundled.
    let mut cmd = Command::new("exiv2");
    cmd.env("LC_ALL", "C").env("LANG", "C");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    cmd
}

pub fn is_available() -> bool {
    command()
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn run(args: &[&str], paths: &[&Path]) -> io::Result<Output> {
    command()
        .args(args)
        .arg("--")
        .args(paths)
        .output()
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("Could not run Exiv2. Install exiv2 and ensure it is on PATH: {error}"),
            )
        })
}

pub fn read_batch(paths: &[PathBuf]) -> io::Result<(Vec<Value>, Vec<String>)> {
    let mut warnings = Vec::new();
    let paths: Vec<&Path> = paths
        .iter()
        .filter_map(|path| {
            if path.to_str().is_some_and(|s| !s.contains(['\r', '\n'])) {
                Some(path.as_path())
            } else {
                warnings.push(format!(
                    "{}: Exiv2 requires a UTF-8 filename without line breaks",
                    path.display()
                ));
                None
            }
        })
        .collect();
    if paths.is_empty() {
        return Ok((Vec::new(), warnings));
    }
    let mut records: Vec<Map<String, Value>> = paths
        .iter()
        .map(|p| {
            let mut tags = Map::new();
            tags.insert("SourceFile".into(), json!(p.to_string_lossy()));
            if let Ok(meta) = fs::metadata(p) {
                tags.insert("System:FileSize".into(), json!(meta.len()));
            }
            tags
        })
        .collect();
    // Summary supplies content-derived MIME type and native dimensions; selected
    // raw tags supply EXIF/XMP without translating enums or Unicode comments.
    let summary = run(&["-ps"], &paths)?;
    for line in String::from_utf8_lossy(&summary.stdout).lines() {
        let Some((index, line)) = file_line(line, &paths) else {
            continue;
        };
        if let Some((label, value)) = line.split_once(':') {
            match label.trim() {
                "MIME type" => {
                    records[index].insert("File:MIMEType".into(), json!(value.trim()));
                }
                "Image size" => {
                    if let Some((width, height)) = value.trim().split_once(" x ")
                        && let (Ok(width), Ok(height)) =
                            (width.parse::<u64>(), height.parse::<u64>())
                        && width > 0
                        && height > 0
                    {
                        records[index].insert("File:ImageWidth".into(), json!(width));
                        records[index].insert("File:ImageHeight".into(), json!(height));
                    }
                }
                _ => {}
            }
        }
    }
    // Exiv2 may emit useful records before a per-file error (for example an
    // unconvertible comment in its summary). Preserve those records and errors.
    let summary_stderr = String::from_utf8_lossy(&summary.stderr);
    if !summary_stderr.trim().is_empty() {
        warnings.push(format!("Exiv2: {}", summary_stderr.trim()));
    }

    // Only run the tag extraction pass on files that `-ps` recognized as image or video,
    // avoiding wasted work and duplicate stderr noise on unsupported/non-media files.
    let recognized: Vec<(usize, &Path)> = paths
        .iter()
        .enumerate()
        .filter(|(i, _)| {
            records[*i]
                .get("File:MIMEType")
                .and_then(Value::as_str)
                .is_some_and(|mime| mime.starts_with("image/") || mime.starts_with("video/"))
        })
        .map(|(i, &p)| (i, p))
        .collect();
    if !recognized.is_empty() {
        let recognized_paths: Vec<&Path> = recognized.iter().map(|&(_, p)| p).collect();
        let mut args = vec!["-Pkv"];
        for name in FIELDS {
            args.extend(["-g", name]);
        }
        let metadata = run(&args, &recognized_paths)?;
        for line in String::from_utf8_lossy(&metadata.stdout).lines() {
            let Some((sub_index, line)) = file_line(line, &recognized_paths) else {
                continue;
            };
            let orig_index = recognized[sub_index].0;
            if let Some((key, value)) = line.split_once(char::is_whitespace) {
                insert_tag(&mut records[orig_index], key, value.trim());
            }
        }
        let metadata_stderr = String::from_utf8_lossy(&metadata.stderr);
        if !metadata_stderr.trim().is_empty() {
            warnings.push(format!("Exiv2: {}", metadata_stderr.trim()));
        }
    }
    let mut result = Vec::new();
    for (path, mut tags) in paths.iter().zip(records) {
        let Some(mime) = tags.get("File:MIMEType").and_then(Value::as_str) else {
            warnings.push(format!(
                "{}: Exiv2 could not identify this file",
                path.display()
            ));
            continue;
        };
        if !mime.starts_with("image/") && !mime.starts_with("video/") {
            continue;
        }
        let format = file_type(mime, &tags, path);
        tags.insert("File:FileType".into(), json!(format));
        finish_tags(&mut tags);
        result.push(Value::Object(tags));
    }
    Ok((result, warnings))
}

fn file_line<'a>(line: &'a str, paths: &[&Path]) -> Option<(usize, &'a str)> {
    if paths.len() == 1 {
        return Some((0, line));
    }
    paths
        .iter()
        .enumerate()
        .filter_map(|(i, path)| {
            let name = path.to_str()?;
            let tail = line.strip_prefix(name)?;
            tail.starts_with(char::is_whitespace)
                .then_some((i, tail.trim_start(), name.len()))
        })
        .max_by_key(|(_, _, len)| *len)
        .map(|(i, text, _)| (i, text))
}

fn file_type(mime: &str, tags: &Map<String, Value>, path: &Path) -> String {
    let format = match mime {
        "image/jpeg" => "JPEG",
        "image/png" => "PNG",
        "image/gif" => "GIF",
        "image/webp" => "WEBP",
        "image/avif" => "AVIF",
        "image/heic" | "image/heif" => "HEIC",
        "image/jxl" => "JXL",
        "image/jp2" => "JP2",
        "image/x-photoshop" => "PSD",
        "image/tiff" if tags.contains_key("IFD0:DNGVersion") => "DNG",
        "image/tiff" => {
            // Exiv2 reports JPEG XR's TIFF-like container as image/tiff.
            let mut header = [0; 4];
            if fs::File::open(path)
                .and_then(|mut f| f.read_exact(&mut header))
                .is_ok()
                && header == [b'I', b'I', 0xbc, 1]
            {
                "JXR"
            } else {
                "TIFF"
            }
        }
        "video/quicktime" => "MOV",
        "video/mp4" => "MP4",
        _ => mime.rsplit(['/', '-']).next().unwrap_or("IMG"),
    };
    format.to_ascii_uppercase()
}

fn numeric(text: &str) -> Option<f64> {
    let value = if let Some((a, b)) = text.split_once('/') {
        a.parse::<f64>().ok()? / b.parse::<f64>().ok()?
    } else {
        text.parse().ok()?
    };
    value.is_finite().then_some(value)
}

fn insert_tag(tags: &mut Map<String, Value>, key: &str, text: &str) {
    let mut parts = key.splitn(3, '.');
    let (Some(kind), Some(group), Some(name)) = (parts.next(), parts.next(), parts.next()) else {
        return;
    };
    let group = match (kind, group) {
        ("Exif", "Image") => "IFD0".to_owned(),
        ("Exif", "Photo") => "ExifIFD".to_owned(),
        ("Exif", "Thumbnail") => "IFD1".to_owned(),
        ("Exif", "GPSInfo") => "GPS".to_owned(),
        ("Exif", group) => group.to_owned(),
        ("Xmp", "video") => "Video".to_owned(),
        ("Xmp", group) => format!("XMP-{group}"),
        _ => return,
    };
    let name = match name {
        "ISOSpeedRatings" => "ISO",
        "PixelXDimension" | "SourceImageWidth" => "ImageWidth",
        "PixelYDimension" | "ImageLength" | "SourceImageHeight" => "ImageHeight",
        "DateTimeDigitized" => "CreateDate",
        "LensIDNumber" | "LensType" => "LensID",
        name => name,
    };
    let value = match name {
        "Make"
        | "Model"
        | "LensModel"
        | "LensID"
        | "Lens"
        | "DNGVersion"
        | "OffsetTimeOriginal"
        | "OffsetTimeDigitized"
        | "SubSecTimeOriginal"
        | "SubSecTimeDigitized"
        | "GPSLatitude"
        | "GPSLongitude"
        | "GPSLatitudeRef"
        | "GPSLongitudeRef" => json!(text),
        "DateTimeOriginal" | "CreateDate" => {
            // Exiv2 emits XMP dates in ISO form; the existing scanner expects EXIF form.
            json!(if text.as_bytes().get(4) == Some(&b'-') {
                text.replacen('-', ":", 2).replacen('T', " ", 1)
            } else {
                text.to_owned()
            })
        }
        "ExposureTime" => json!(text),
        "FocalLength" => {
            let Some(n) = numeric(text) else { return };
            json!(format!("{n:.1} mm"))
        }
        "Orientation" | "Rating" | "ImageWidth" | "ImageHeight" | "ISO" => {
            let Some(n) = numeric(text) else { return };
            json!(n as i64)
        }
        "FNumber" | "Duration" => {
            let Some(mut n) = numeric(text) else { return };
            if name == "Duration" && group == "Video" {
                n /= 1000.;
            }
            json!(n)
        }
        _ => return,
    };
    tags.entry(format!("{group}:{name}")).or_insert(value);
}

fn finish_tags(tags: &mut Map<String, Value>) {
    for (date, subsec, output) in [
        (
            "DateTimeOriginal",
            "SubSecTimeOriginal",
            "SubSecDateTimeOriginal",
        ),
        ("CreateDate", "SubSecTimeDigitized", "SubSecCreateDate"),
    ] {
        if let (Some(date), Some(subsec)) = (
            tags.get(&format!("ExifIFD:{date}")).and_then(Value::as_str),
            tags.get(&format!("ExifIFD:{subsec}"))
                .and_then(Value::as_str),
        ) && date.len() == 19
            && !subsec.is_empty()
            && subsec.bytes().all(|b| b.is_ascii_digit())
        {
            tags.insert(
                format!("Composite:{output}"),
                json!(format!("{date}.{subsec}")),
            );
        }
    }
    for group in ["GPS", "XMP-exif"] {
        for name in ["GPSLatitude", "GPSLongitude"] {
            let key = format!("{group}:{name}");
            if let Some(value) = tags.get(&key).and_then(Value::as_str) {
                let reference = tags
                    .get(&format!("{group}:{name}Ref"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let direction = value
                    .chars()
                    .last()
                    .filter(|c| matches!(c, 'N' | 'S' | 'E' | 'W'))
                    .map(|c| c.to_string())
                    .unwrap_or(reference.to_owned());
                let values: Option<Vec<f64>> = value
                    .trim_end_matches(['N', 'S', 'E', 'W'])
                    .split([',', ' '])
                    .filter(|s| !s.is_empty())
                    .map(numeric)
                    .collect();
                if let Some(values) = values
                    && !values.is_empty()
                    && values.len() <= 3
                {
                    let degrees = values[0]
                        + values.get(1).copied().unwrap_or(0.) / 60.
                        + values.get(2).copied().unwrap_or(0.) / 3600.;
                    tags.insert(key, json!(format!("{degrees:.6}° {direction}").trim()));
                }
            }
        }
    }
}

const FIELDS: &[&str] = &[
    ".Make",
    ".Model",
    ".Lens",
    ".FocalLength",
    ".FNumber",
    ".ExposureTime",
    ".ISO",
    ".ImageWidth",
    ".ImageLength",
    ".ImageHeight",
    ".PixelXDimension",
    ".PixelYDimension",
    ".SourceImageWidth",
    ".SourceImageHeight",
    ".Orientation",
    ".Rating",
    ".DateTimeOriginal",
    ".DateTimeDigitized",
    ".CreateDate",
    ".OffsetTimeOriginal",
    ".OffsetTimeDigitized",
    ".SubSecTimeOriginal",
    ".SubSecTimeDigitized",
    ".GPSLatitude",
    ".GPSLongitude",
    ".DNGVersion",
    ".Duration",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_values_ratings_dates_and_gps() {
        let mut tags = Map::new();
        for (key, value) in [
            ("Exif.Photo.FNumber", "14/5"),
            ("Exif.Photo.ExposureTime", "1/8000"),
            ("Exif.Photo.FocalLength", "35/1"),
            ("Exif.Image.Orientation", "6"),
            ("Exif.Image.Rating", "2"),
            ("Xmp.xmp.Rating", "-1"),
            ("Exif.Photo.DateTimeOriginal", "2024:01:03 12:30:15"),
            ("Exif.Photo.SubSecTimeOriginal", "012"),
            ("Exif.Photo.OffsetTimeOriginal", "+05:45"),
            ("Xmp.xmp.CreateDate", "2024-01-03T12:30:15-03:00"),
            ("Exif.GPSInfo.GPSLatitude", "27/1 42/1 1512/100"),
            ("Exif.GPSInfo.GPSLatitudeRef", "N"),
            ("Xmp.video.Duration", "1500"),
        ] {
            insert_tag(&mut tags, key, value);
        }
        finish_tags(&mut tags);
        let mut value = Value::Object(tags);
        super::super::normalize(&mut value);
        assert_eq!(value["FNumber"], 2.8);
        assert_eq!(value["ExposureTime"], "1/8000");
        assert_eq!(value["FocalLength"], "35.0 mm");
        assert_eq!(value["Orientation"].as_u64(), Some(6));
        assert_eq!(value["Rating"], -1);
        assert_eq!(value["SubSecDateTimeOriginal"], "2024:01:03 12:30:15.012");
        assert_eq!(value["OffsetTimeOriginal"], "+05:45");
        assert_eq!(value["CreateDate"], "2024:01:03 12:30:15-03:00");
        assert_eq!(value["GPSLatitude"], "27.704200° N");
        assert_eq!(value["Duration"], 1.5);
        insert_tag(value.as_object_mut().unwrap(), "Exif.Photo.FNumber", "1/0");
        assert_eq!(value["ExifIFD:FNumber"], 2.8);
    }

    #[test]
    fn matches_batch_filenames_with_spaces_and_shared_prefixes() {
        let paths = [Path::new("/photos/a"), Path::new("/photos/a b 日本.jpg")];
        assert_eq!(
            file_line("/photos/a b 日本.jpg  Exif.Image.Make  Test", &paths),
            Some((1, "Exif.Image.Make  Test"))
        );
        assert!(file_line("/photos/absent  Exif.Image.Make Test", &paths).is_none());
    }

    #[test]
    fn system_exiv2_reads_tagged_batch_and_reports_bad_files() {
        if command().arg("--version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let jpg = dir.path().join("photo 日本 with spaces.data");
        fs::copy(crate::test_image("tagged/common/sample.jpg"), &jpg).unwrap();
        let bad = dir.path().join("empty.jpg");
        fs::write(&bad, []).unwrap();
        let paths = [
            jpg.clone(),
            crate::test_image("tagged/raw/Nikon_D2H.nef"),
            crate::test_image("tagged/raw/Canon_EOS-5D-Mark-III.dng"),
            crate::test_image("tagged/web/sample_animated.avif"),
            bad,
        ];
        let (records, warnings) = read_batch(&paths).unwrap();
        assert_eq!(records.len(), 4, "{warnings:?}");
        assert!(!warnings.is_empty());
        let mut photo = records
            .iter()
            .find(|r| r["SourceFile"] == jpg.to_string_lossy().as_ref())
            .unwrap()
            .clone();
        super::super::normalize(&mut photo);
        assert_eq!(photo["FileType"], "JPEG");
        assert_eq!(photo["Rating"], 1);
        assert_eq!(photo["Orientation"], 6);
        assert_eq!(photo["Make"], "Test Camera");
        assert_eq!(
            photo["SubSecDateTimeOriginal"],
            "2024:01:03 12:30:15.123456"
        );
        let formats: Vec<_> = records
            .iter()
            .filter_map(|r| r["File:FileType"].as_str())
            .collect();
        assert!(formats.contains(&"NEF"));
        assert!(formats.contains(&"DNG"));
        assert!(formats.contains(&"AVIF"));
    }
}
