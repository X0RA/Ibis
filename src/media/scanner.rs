use super::{ExifDecoder, ScanFilter, metadata, scan_filter};
use chrono::{DateTime, Local, Utc};
use serde_json::Value;
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use walkdir::WalkDir;

#[derive(Debug, Clone)]
pub struct ImageEntry {
    pub path: PathBuf,
    pub format: String,
    pub orientation: u8,
    pub video: bool,
    pub date: Option<DateTime<Utc>>,
    pub metadata: Value,
    pub source: &'static str,
}

impl ImageEntry {
    pub fn date_label(&self) -> String {
        self.date
            .map(|date| {
                date.with_timezone(&Local)
                    .format("%Y-%m-%d %H:%M:%S%.3f")
                    .to_string()
            })
            .unwrap_or_else(|| "Unknown date".into())
    }
}

#[derive(Debug, Default)]
pub struct ScanReport {
    pub images: Vec<ImageEntry>,
    pub warnings: Vec<String>,
}

/// Discover by content using exiftool-rs with external ExifTool fallback, without decoding pixels.
/// Directory symlinks are not followed, preventing cycles and escapes.
#[cfg(test)]
pub fn scan(directory: &Path) -> io::Result<ScanReport> {
    scan_depth(directory, true)
}

#[cfg(test)]
pub fn scan_depth(directory: &Path, recursive: bool) -> io::Result<ScanReport> {
    scan_depth_with_progress(
        directory,
        recursive,
        ExifDecoder::Auto,
        ScanFilter::default(),
        |_, _| {},
    )
}

/// Report checked files against a fixed total, after discovering the input set.
/// `None` denotes directory discovery, where a percentage is not yet meaningful.
pub fn scan_depth_with_progress(
    directory: &Path,
    recursive: bool,
    decoder: ExifDecoder,
    scan_filter: ScanFilter,
    mut progress: impl FnMut(usize, Option<usize>),
) -> io::Result<ScanReport> {
    progress(0, None);
    let directory = crate::paths::canonicalize(directory)?;
    if !directory.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Please choose a directory",
        ));
    }
    let mut report = ScanReport::default();
    let mut files = Vec::new();
    // Never re-import our own generated thumbnails or files in the user's trash.
    let excluded = [
        crate::paths::cache_dir(),
        crate::paths::data_dir(),
        crate::paths::config_dir(),
        crate::paths::data_base().join("Trash"),
    ];
    for entry in WalkDir::new(&directory)
        .follow_links(false)
        .max_depth(if recursive { usize::MAX } else { 1 })
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            !excluded.iter().any(|p| e.path() == p)
                && !scan_filter::is_excluded_entry_name(e.file_name(), e.file_type().is_dir())
        })
    {
        match entry {
            Ok(entry) if entry.file_type().is_file() => {
                match scan_filter::matches_file(entry.path(), scan_filter) {
                    Ok(true) => files.push(entry.into_path()),
                    Ok(false) => {}
                    Err(error) => report
                        .warnings
                        .push(format!("{}: {error}", entry.path().display())),
                }
            }
            Ok(_) => {}
            Err(error) => report.warnings.push(error.to_string()),
        }
    }
    let total = files.len();
    progress(0, Some(total));
    let mut completed = 0;
    let reader = matches!(decoder, ExifDecoder::Auto | ExifDecoder::Rust)
        .then(metadata::rust_reader::Reader::new);
    for batch in files.chunks(64) {
        match decoder {
            ExifDecoder::Auto => inspect_batch(batch, &mut report, reader.as_ref().unwrap())?,
            ExifDecoder::Exiftool => inspect_exiftool_batch(batch, &mut report)?,
            ExifDecoder::Exiv2 => {
                let (records, warnings) = metadata::exiv2::read_batch(batch)?;
                report.warnings.extend(warnings);
                append_records(records, &mut report);
            }
            ExifDecoder::Rust => {
                for path in batch {
                    match reader.as_ref().unwrap().read(path) {
                        Ok(record) => append_records(vec![record], &mut report),
                        Err(error) => report
                            .warnings
                            .push(format!("{}: exiftool-rs: {error}", path.display())),
                    }
                }
            }
        }
        completed += batch.len();
        progress(completed, Some(total));
    }
    report.images.sort_by(|a, b| match (a.date, b.date) {
        (Some(a_date), Some(b_date)) => a_date.cmp(&b_date).then_with(|| a.path.cmp(&b.path)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.path.cmp(&b.path),
    });
    Ok(report)
}

/// Inspect a single media file (e.g. a cached device original) into an `ImageEntry`.
pub fn inspect_file(path: &Path, decoder: ExifDecoder, is_video_hint: bool) -> ImageEntry {
    let batch = [path.to_path_buf()];
    let mut report = ScanReport::default();
    let _ = match decoder {
        ExifDecoder::Auto => {
            let reader = metadata::rust_reader::Reader::new();
            inspect_batch(&batch, &mut report, &reader)
        }
        ExifDecoder::Exiftool => inspect_exiftool_batch(&batch, &mut report),
        ExifDecoder::Exiv2 => metadata::exiv2::read_batch(&batch).map(|(records, _)| {
            append_records(records, &mut report);
        }),
        ExifDecoder::Rust => {
            let reader = metadata::rust_reader::Reader::new();
            if let Ok(record) = reader.read(path) {
                append_records(vec![record], &mut report);
            }
            Ok(())
        }
    };
    if let Some(entry) = report.images.into_iter().next() {
        return entry;
    }
    let format = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_uppercase())
        .unwrap_or_default();
    let fs_meta = fs::metadata(path).ok();
    let mut metadata = serde_json::Map::new();
    if let Some(size) = fs_meta.as_ref().map(|m| m.len()) {
        metadata.insert("FileSize".into(), Value::from(size));
    }
    ImageEntry {
        path: path.to_path_buf(),
        format,
        orientation: 1,
        video: is_video_hint,
        date: fs_meta
            .and_then(|m| m.modified().ok())
            .map(DateTime::<Utc>::from),
        metadata: Value::Object(metadata),
        source: "File modified",
    }
}

fn inspect_batch(
    paths: &[PathBuf],
    report: &mut ScanReport,
    reader: &metadata::rust_reader::Reader,
) -> io::Result<()> {
    inspect_with_reader(
        paths,
        report,
        |path| reader.read(path),
        inspect_exiftool_batch,
    )
}

fn inspect_with_reader(
    paths: &[PathBuf],
    report: &mut ScanReport,
    mut read: impl FnMut(&Path) -> Result<Value, String>,
    fallback: impl FnOnce(&[PathBuf], &mut ScanReport) -> io::Result<()>,
) -> io::Result<()> {
    let mut retry = Vec::new();
    for path in paths {
        match read(path) {
            Ok(record) => append_records(vec![record], report),
            Err(_) => retry.push(path.clone()),
        }
    }
    if !retry.is_empty() {
        fallback(&retry, report)?;
    }
    Ok(())
}

fn inspect_exiftool_batch(paths: &[PathBuf], report: &mut ScanReport) -> io::Result<()> {
    let (records, warnings) = metadata::exiftool::read_batch(paths)?;
    append_records(records, report);
    if report.warnings.is_empty() {
        report.warnings.extend(warnings);
    }
    Ok(())
}

fn append_records(records: Vec<Value>, report: &mut ScanReport) {
    for record in records {
        let mut record = record;
        metadata::normalize(&mut record);
        let Some(path) = record["SourceFile"].as_str().map(PathBuf::from) else {
            continue;
        };
        // ExifTool recognizes image containers and camera RAW formats by their content,
        // including files with missing, uppercase, or incorrect extensions.
        let is_image = record["MIMEType"]
            .as_str()
            .is_some_and(|mime| mime.starts_with("image/"));
        let is_video = record["MIMEType"]
            .as_str()
            .is_some_and(|mime| mime.starts_with("video/"));
        if !is_image && !is_video {
            if let Some(error) = record["Error"].as_str()
                && error != "Unknown file type"
                && error != "File is empty"
            {
                report.warnings.push(format!("{}: {error}", path.display()));
            }
            continue;
        }
        if let Some(warning) = record["Warning"].as_str().or(record["Error"].as_str()) {
            report
                .warnings
                .push(format!("{}: {warning}", path.display()));
        }
        let has_file_size = record["FileSize"].as_u64().is_some()
            || record["FileSize"]
                .as_f64()
                .is_some_and(|v| v.is_finite() && v >= 0.0);
        let capture = metadata::capture_date(&record);
        let mut cached_meta: Option<fs::Metadata> = None;
        let (date, source) = match capture {
            Some((date, source)) => (Some(date), source),
            None => match fs::metadata(&path) {
                Ok(metadata) => {
                    let result = match metadata.modified().or_else(|_| metadata.created()) {
                        Ok(date) => (Some(DateTime::<Utc>::from(date)), "File timestamp"),
                        Err(_) => (None, "Unknown"),
                    };
                    cached_meta = Some(metadata);
                    result
                }
                Err(error) => {
                    report.warnings.push(format!("{}: {error}", path.display()));
                    (None, "Unknown")
                }
            },
        };
        if !has_file_size
            && let Some(size) = cached_meta
                .or_else(|| fs::metadata(&path).ok())
                .map(|m| m.len())
            && let Some(obj) = record.as_object_mut()
        {
            obj.insert("FileSize".into(), Value::from(size));
        }
        report.images.push(ImageEntry {
            metadata: record.clone(),
            video: is_video,
            orientation: record["Orientation"].as_u64().unwrap_or(1) as u8,
            path,
            format: record["FileType"].as_str().unwrap_or("IMG").to_owned(),
            date,
            source,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tagged_readers_agree_on_app_metadata() {
        let root = crate::test_image("tagged");
        let reference: Value =
            serde_json::from_slice(&fs::read(root.join("reference.json")).unwrap()).unwrap();
        let reader = metadata::rust_reader::Reader::new();
        let mut differences = Vec::new();
        for name in reference.as_object().unwrap().keys() {
            let path = root.join(name);
            let mut external = ScanReport::default();
            inspect_exiftool_batch(std::slice::from_ref(&path), &mut external).unwrap();
            let mut native = ScanReport::default();
            append_records(vec![reader.read(&path).unwrap()], &mut native);
            assert_eq!(native.images.len(), external.images.len(), "{name}");
            let (Some(a), Some(b)) = (native.images.first(), external.images.first()) else {
                continue;
            };
            for field in [
                "Make",
                "Model",
                "LensModel",
                "LensID",
                "Lens",
                "FocalLength",
                "FNumber",
                "ExposureTime",
                "ISO",
                "ImageWidth",
                "ImageHeight",
                "FileSize",
                "Duration",
                "GPSLatitude",
                "GPSLongitude",
                "Rating",
                "MIMEType",
                "FileType",
                "CompressorID",
                "CompressorName",
                "VideoCodecID",
                "VideoCodec",
                "VideoEncoding",
                "CodecID",
                "CompatibleBrands",
                "Orientation",
                "SubSecDateTimeOriginal",
                "DateTimeOriginal",
                "SubSecCreateDate",
                "CreateDate",
                "OffsetTimeOriginal",
                "OffsetTimeDigitized",
            ] {
                if a.metadata[field] != b.metadata[field] {
                    differences.push(format!(
                        "{name} {field}: Rust {} / external {}",
                        a.metadata[field], b.metadata[field]
                    ));
                }
            }
            assert_eq!(
                (a.date, a.source, a.orientation, a.video),
                (b.date, b.source, b.orientation, b.video),
                "{name}"
            );
            assert_eq!(
                metadata::codec_label(&a.metadata, &a.format, a.video),
                metadata::codec_label(&b.metadata, &b.format, b.video),
                "{name} codec_label"
            );
            if name == "raw/Nikon_D2H.nef" {
                assert_eq!(a.metadata["ImageWidth"], 2496);
                assert_eq!(a.metadata["ImageHeight"], 1648);
            }
            if name == "web/sample_animated.avif" {
                assert_eq!(a.format, "AVIF");
                assert!(!a.video);
            }
        }
        assert!(differences.is_empty(), "{}", differences.join("\n"));
    }

    #[test]
    fn rust_reader_handles_a_photo_without_fallback() {
        let path = crate::test_image("common/sample.jpg");
        let reader = metadata::rust_reader::Reader::new();
        let mut report = ScanReport::default();
        inspect_with_reader(
            std::slice::from_ref(&path),
            &mut report,
            |p| reader.read(p),
            |_, _| panic!("valid JPEG should be read in Rust"),
        )
        .unwrap();
        assert_eq!(report.images.len(), 1);
        assert_eq!(report.images[0].path, path);
        assert_eq!(report.images[0].format, "JPEG");
    }

    #[test]
    fn empty_file_uses_external_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unknown.data");
        fs::write(&path, b"").unwrap();
        let reader = metadata::rust_reader::Reader::new();
        let mut report = ScanReport::default();
        let mut retried = false;
        inspect_with_reader(
            std::slice::from_ref(&path),
            &mut report,
            |p| reader.read(p),
            |paths, report| {
                retried = true;
                assert_eq!(paths, std::slice::from_ref(&path));
                inspect_exiftool_batch(paths, report)
            },
        )
        .unwrap();
        assert!(retried);
        assert!(report.images.is_empty());
    }

    #[test]
    fn only_errors_are_batched_for_fallback() {
        let paths: Vec<_> = ["photo.jpg", "unsupported.jxl", "notes.txt", "broken.raw"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        let mut report = ScanReport::default();
        inspect_with_reader(&paths, &mut report, |path| {
            match path.to_str().unwrap() {
                "photo.jpg" => Ok(json!({"SourceFile":"photo.jpg", "MIMEType":"image/jpeg", "FileType":"JPEG"})),
                "notes.txt" => Ok(json!({"SourceFile":"notes.txt", "MIMEType":"text/plain"})),
                _ => Err("reader failed".into()),
            }
        }, |retry, report| {
            assert_eq!(retry, &[paths[1].clone(), paths[3].clone()]);
            append_records(vec![json!({"SourceFile":"unsupported.jxl", "MIMEType":"image/jxl", "FileType":"JXL"})], report);
            Ok(())
        }).unwrap();
        assert_eq!(report.images.len(), 2);
    }

    #[test]
    fn fallback_failure_is_reported() {
        let mut report = ScanReport::default();
        let error = inspect_with_reader(
            &[PathBuf::from("file")],
            &mut report,
            |_| Err("unsupported".into()),
            |_, _| {
                Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "ExifTool unavailable",
                ))
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn progress_counts_checked_files_and_finishes_at_the_exact_total() {
        let dir = tempfile::tempdir().unwrap();
        let sample = fs::read(crate::test_image("common/sample.jpg")).unwrap();
        for i in 0..130 {
            fs::write(dir.path().join(format!("{i}.jpg")), &sample).unwrap();
        }
        fs::write(dir.path().join("main.py"), "print('skip me')\n").unwrap();
        fs::write(dir.path().join("notes.txt"), "not an image").unwrap();
        let mut updates = Vec::new();
        let report = scan_depth_with_progress(
            dir.path(),
            true,
            ExifDecoder::Auto,
            ScanFilter::MagicBytes,
            |done, total| updates.push((done, total)),
        )
        .unwrap();
        assert_eq!(report.images.len(), 130);
        assert!(report.warnings.is_empty());
        assert_eq!(
            updates,
            [
                (0, None),
                (0, Some(130)),
                (64, Some(130)),
                (128, Some(130)),
                (130, Some(130))
            ]
        );
        let empty = tempfile::tempdir().unwrap();
        fs::write(empty.path().join("main.py"), "print('skip me')\n").unwrap();
        updates.clear();
        let skipped = scan_depth_with_progress(
            empty.path(),
            true,
            ExifDecoder::Auto,
            ScanFilter::MagicBytes,
            |done, total| updates.push((done, total)),
        )
        .unwrap();
        assert!(skipped.images.is_empty());
        assert_eq!(updates, [(0, None), (0, Some(0))]);
    }

    #[test]
    fn scan_filter_modes_handle_renamed_and_non_media_files() {
        let dir = tempfile::tempdir().unwrap();
        let normal = dir.path().join("photo.jpg");
        let renamed = dir.path().join("renamed.data");
        let script = dir.path().join("main.py");
        let apple_double = dir.path().join("._photo.jpg");
        fs::copy(crate::test_image("tagged/common/sample.jpg"), &normal).unwrap();
        fs::copy(crate::test_image("tagged/common/sample.jpg"), &renamed).unwrap();
        fs::write(&script, "print('hello')\n").unwrap();
        fs::write(&apple_double, b"\x00\x05\x16\x07\x00\x02\x00\x00Mac OS X").unwrap();

        let magic = scan_depth_with_progress(
            dir.path(),
            true,
            ExifDecoder::Rust,
            ScanFilter::MagicBytes,
            |_, _| {},
        )
        .unwrap();
        assert_eq!(magic.images.len(), 2);
        assert!(magic.warnings.is_empty(), "{:?}", magic.warnings);

        let by_ext = scan_depth_with_progress(
            dir.path(),
            true,
            ExifDecoder::Rust,
            ScanFilter::Extension,
            |_, _| {},
        )
        .unwrap();
        assert_eq!(by_ext.images.len(), 1);
        assert_eq!(by_ext.images[0].path, normal);
        assert!(by_ext.warnings.is_empty(), "{:?}", by_ext.warnings);

        // Non-media files must never reach Exiv2 when Exiv2 is installed.
        if metadata::exiv2::is_available() {
            for (mode, expected) in [(ScanFilter::MagicBytes, 2), (ScanFilter::Extension, 1)] {
                let exiv2_report =
                    scan_depth_with_progress(dir.path(), true, ExifDecoder::Exiv2, mode, |_, _| {})
                        .unwrap();
                assert_eq!(exiv2_report.images.len(), expected);
                assert!(
                    exiv2_report.warnings.is_empty(),
                    "mode {mode:?} emitted unexpected Exiv2 warnings: {:?}",
                    exiv2_report.warnings
                );
            }
        }
    }

    #[test]
    fn capture_priority_offsets_subseconds_and_invalid_dates() {
        let record = json!({"SubSecDateTimeOriginal":"2024:10:26 19:53:08.123+11:00",
            "CreateDate":"2025:01:01 00:00:00"});
        let (date, source) = metadata::capture_date(&record).unwrap();
        assert_eq!(date.to_rfc3339(), "2024-10-26T08:53:08.123+00:00");
        assert_eq!(source, "EXIF capture date");
        assert_eq!(
            metadata::parse_date("2024:10:26 19:53:08", Some("+11:00"))
                .unwrap()
                .timestamp(),
            date.timestamp()
        );
        assert!(metadata::parse_date("0000:00:00 00:00:00", None).is_none());
        assert_eq!(
            metadata::capture_date(
                &json!({"DateTimeOriginal":"bad", "CreateDate":"2024:01:01 00:00:00+00:00"})
            )
            .unwrap()
            .1,
            "EXIF digitized date"
        );
    }

    #[test]
    fn videos_are_discovered_by_content_even_with_photo_extensions() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("clip.JPG");
        fs::copy(crate::test_image("video/sample.mp4"), &path).unwrap();
        let report = scan(root.path()).unwrap();
        assert_eq!(report.images.len(), 1);
        assert!(report.images[0].video);
        assert_eq!(report.images[0].format, "MP4");
        assert_eq!(
            metadata::codec_label(
                &report.images[0].metadata,
                &report.images[0].format,
                report.images[0].video
            ),
            "H.264"
        );
        assert_eq!(report.images[0].path, path);
    }

    #[test]
    fn video_codecs_match_across_rust_and_external_exiftool() {
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cases = [
            ("h264.mp4", "libx264", "H.264"),
            ("hevc.mp4", "libx265", "HEVC (H.265)"),
            ("prores.mov", "prores_ks", "ProRes"),
            ("mjpeg.avi", "mjpeg", "MJPEG"),
            ("vp9.webm", "libvpx-vp9", "VP9"),
        ];
        let mut generated = Vec::new();
        for (file, encoder, expected) in cases {
            let out = dir.path().join(file);
            let status = std::process::Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=c=blue:s=64x64:d=0.1",
                    "-frames:v",
                    "1",
                    "-c:v",
                    encoder,
                ])
                .arg(&out)
                .status();
            if status.is_ok_and(|s| s.success()) && out.exists() {
                generated.push((out, expected));
            }
        }
        // Also generate an audio-first WebM (Track 1 = Opus audio, Track 2 = VP9 video)
        // to ensure audio track CodecID never shadows the video codec.
        let audio_first = dir.path().join("audio_first_vp9.webm");
        let af_status = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=mono:d=0.1",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=64x64:d=0.1",
                "-map",
                "0:a",
                "-map",
                "1:v",
                "-frames:v",
                "1",
                "-c:a",
                "libopus",
                "-c:v",
                "libvpx-vp9",
            ])
            .arg(&audio_first)
            .status();
        if af_status.is_ok_and(|s| s.success()) && audio_first.exists() {
            generated.push((audio_first, "VP9"));
        }
        assert!(
            !generated.is_empty(),
            "ffmpeg did not produce any test video clips"
        );
        let reader = metadata::rust_reader::Reader::new();
        for (path, expected) in generated {
            let mut auto_report = ScanReport::default();
            inspect_batch(std::slice::from_ref(&path), &mut auto_report, &reader).unwrap();
            let mut ext_report = ScanReport::default();
            inspect_exiftool_batch(std::slice::from_ref(&path), &mut ext_report).unwrap();
            let auto_entry = auto_report
                .images
                .first()
                .unwrap_or_else(|| panic!("Auto scan missed {}", path.display()));
            let ext_entry = ext_report
                .images
                .first()
                .unwrap_or_else(|| panic!("ExifTool scan missed {}", path.display()));
            let auto_codec =
                metadata::codec_label(&auto_entry.metadata, &auto_entry.format, auto_entry.video);
            let ext_codec =
                metadata::codec_label(&ext_entry.metadata, &ext_entry.format, ext_entry.video);
            assert_eq!(
                auto_codec,
                expected,
                "Auto reader codec mismatch for {} (metadata: {})",
                path.display(),
                auto_entry.metadata
            );
            assert_eq!(
                ext_codec,
                expected,
                "ExifTool codec mismatch for {} (metadata: {})",
                path.display(),
                ext_entry.metadata
            );
        }
    }

    #[test]
    fn scans_nested_content_and_sorts_timestamp_fallbacks() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("nested")).unwrap();
        let older = root.path().join("nested/older.data");
        let newer = root.path().join("NEWER.GIF");
        fs::copy(crate::test_image("common/sample.gif"), &older).unwrap();
        fs::copy(crate::test_image("common/sample.gif"), &newer).unwrap();
        for (path, seconds) in [(&older, 1000), (&newer, 2000)] {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(
                    fs::FileTimes::new().set_modified(
                        std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds),
                    ),
                )
                .unwrap();
        }
        fs::write(root.path().join("notes.txt"), "not an image").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.path(), root.path().join("nested/loop")).unwrap();
        let report = scan(root.path()).unwrap();
        assert_eq!(report.images.len(), 2);
        assert_eq!(report.images[0].path, older);
        assert_eq!(report.images[1].path, newer);
        assert_eq!(report.images[0].source, "File timestamp");
        assert_eq!(report.images[0].format, "GIF");
        assert!(!report.images[0].video);
        assert_eq!(report.images[0].date.unwrap().timestamp(), 1000);
        assert!(scan(&root.path().join("notes.txt")).is_err());
        assert!(scan(&root.path().join("missing")).is_err());
        let empty = tempfile::tempdir().unwrap();
        assert!(scan(empty.path()).unwrap().images.is_empty());
    }
    #[cfg(windows)]
    #[test]
    fn invalid_unicode_filename_does_not_abort_scan() {
        use std::os::windows::ffi::OsStringExt;
        let root = tempfile::tempdir().unwrap();
        let invalid = root.path().join(std::ffi::OsString::from_wide(&[0xd800]));
        // Truncated JXL container signature passes magic-byte filtering and falls back to ExifTool.
        fs::write(&invalid, b"\x00\x00\x00\x0cJXL \x0d\x0a\x87\x0a").unwrap();
        let photo = root.path().join("photo.jpg");
        fs::copy(crate::test_image("common/sample.jpg"), &photo).unwrap();
        let report = scan(root.path()).unwrap();
        assert_eq!(report.images.len(), 1);
        assert_eq!(report.images[0].path, photo);
        assert_eq!(report.warnings.len(), 1);
        assert!(report.warnings[0].contains("filename cannot be passed"));
        fs::remove_file(photo).unwrap();
        let report = scan(root.path()).unwrap();
        assert!(report.images.is_empty());
        assert_eq!(report.warnings.len(), 1);
    }
    #[test]
    fn file_open_navigation_can_scan_only_the_containing_folder() {
        let d = tempfile::tempdir().unwrap();
        let nested = d.path().join("nested");
        fs::create_dir(&nested).unwrap();
        fs::copy(
            crate::test_image("common/sample.jpg"),
            d.path().join("one.jpg"),
        )
        .unwrap();
        fs::copy(
            crate::test_image("common/sample.jpg"),
            nested.join("two.jpg"),
        )
        .unwrap();
        assert_eq!(scan_depth(d.path(), false).unwrap().images.len(), 1);
        assert_eq!(scan_depth(d.path(), true).unwrap().images.len(), 2);
    }
}
