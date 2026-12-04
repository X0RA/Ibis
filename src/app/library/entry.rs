use crate::media::{ImageEntry, decoder::is_raw};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

pub fn camera_label(e: &ImageEntry) -> String {
    let make = e.metadata["Make"].as_str().unwrap_or("").trim();
    let model = e.metadata["Model"].as_str().unwrap_or("").trim();
    if make.is_empty() && model.is_empty() {
        String::new()
    } else if make.is_empty() || model.to_lowercase().starts_with(&make.to_lowercase()) {
        model.to_string()
    } else if model.is_empty() {
        make.to_string()
    } else {
        format!("{make} {model}")
    }
}

pub fn lens_label(e: &ImageEntry) -> String {
    ["LensModel", "LensID", "Lens"]
        .into_iter()
        .find_map(|key| {
            e.metadata[key]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
        .to_string()
}

pub fn file_size(e: &ImageEntry) -> Option<u64> {
    e.file_size
        .or_else(|| e.metadata["FileSize"].as_u64())
        .or_else(|| {
            e.metadata["FileSize"]
                .as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|v| v as u64)
        })
}

fn raw_dimension(e: &ImageEntry, key: &str) -> Option<u32> {
    let v = e.metadata[key].as_u64().or_else(|| {
        e.metadata[key]
            .as_f64()
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map(|n| n as u64)
    })?;
    u32::try_from(v).ok().filter(|&px| px > 0)
}

pub fn display_width(e: &ImageEntry) -> Option<u32> {
    if matches!(e.orientation, 5..=8) {
        raw_dimension(e, "ImageHeight")
    } else {
        raw_dimension(e, "ImageWidth")
    }
}

pub fn display_height(e: &ImageEntry) -> Option<u32> {
    if matches!(e.orientation, 5..=8) {
        raw_dimension(e, "ImageWidth")
    } else {
        raw_dimension(e, "ImageHeight")
    }
}

pub fn dimensions(e: &ImageEntry) -> Option<(u32, u32)> {
    Some((display_width(e)?, display_height(e)?))
}

pub fn has_gps(e: &ImageEntry) -> bool {
    !e.metadata["GPSLatitude"].is_null() && !e.metadata["GPSLongitude"].is_null()
}

pub fn all_filter_options(
    entries: &[ImageEntry],
) -> (Vec<String>, Vec<String>, Vec<String>, Vec<String>) {
    let mut cameras = std::collections::BTreeSet::new();
    let mut lenses = std::collections::BTreeSet::new();
    let mut formats = std::collections::BTreeSet::new();
    let mut codecs = std::collections::BTreeSet::new();
    for e in entries {
        let cam = camera_label(e);
        if !cam.is_empty() {
            cameras.insert(cam);
        }
        let lens = lens_label(e);
        if !lens.is_empty() {
            lenses.insert(lens);
        }
        let fmt = e.format.trim();
        if !fmt.is_empty() {
            formats.insert(fmt.to_string());
        }
        let codec = codec_label(e);
        if !codec.is_empty() {
            codecs.insert(codec);
        }
    }
    let mut cam_out = Vec::with_capacity(cameras.len() + 1);
    cam_out.push("All cameras".to_string());
    cam_out.extend(cameras);
    let mut lens_out = Vec::with_capacity(lenses.len() + 1);
    lens_out.push("All lenses".to_string());
    lens_out.extend(lenses);
    let mut fmt_out = Vec::with_capacity(formats.len() + 1);
    fmt_out.push("All formats".to_string());
    fmt_out.extend(formats);
    let mut codec_out = Vec::with_capacity(codecs.len() + 1);
    codec_out.push("All codecs".to_string());
    codec_out.extend(codecs);
    (cam_out, lens_out, fmt_out, codec_out)
}

#[allow(dead_code)]
pub fn camera_options(entries: &[ImageEntry]) -> Vec<String> {
    let mut set = std::collections::BTreeSet::new();
    for e in entries {
        let label = camera_label(e);
        if !label.is_empty() {
            set.insert(label);
        }
    }
    let mut out = vec!["All cameras".to_string()];
    out.extend(set);
    out
}

#[allow(dead_code)]
pub fn lens_options(entries: &[ImageEntry]) -> Vec<String> {
    let mut set = std::collections::BTreeSet::new();
    for e in entries {
        let label = lens_label(e);
        if !label.is_empty() {
            set.insert(label);
        }
    }
    let mut out = vec!["All lenses".to_string()];
    out.extend(set);
    out
}

pub fn codec_label(e: &ImageEntry) -> String {
    crate::media::metadata::codec_label(&e.metadata, &e.format, e.video)
}

#[allow(dead_code)]
pub fn format_options(entries: &[ImageEntry]) -> Vec<String> {
    let mut set = std::collections::BTreeSet::new();
    for e in entries {
        let fmt = e.format.trim();
        if !fmt.is_empty() {
            set.insert(fmt.to_string());
        }
    }
    let mut out = vec!["All formats".to_string()];
    out.extend(set);
    out
}

#[allow(dead_code)]
pub fn codec_options(entries: &[ImageEntry]) -> Vec<String> {
    let mut set = std::collections::BTreeSet::new();
    for e in entries {
        let codec = codec_label(e);
        if !codec.is_empty() {
            set.insert(codec);
        }
    }
    let mut out = vec!["All codecs".to_string()];
    out.extend(set);
    out
}
pub fn text(v: &Value, k: &str) -> String {
    match &v[k] {
        Value::String(s) => s.clone(),
        Value::Null => "—".into(),
        v => v.to_string(),
    }
}
pub fn info(e: &ImageEntry) -> String {
    let v = &e.metadata;
    let lens = ["LensModel", "LensID", "Lens"]
        .into_iter()
        .find(|key| !v[*key].is_null())
        .unwrap_or("LensModel");
    format!(
        "{}\n\nCamera  {} {}\nLens  {}\nFocal length  {}\nAperture  {}\nShutter  {} s\nISO  {}\nDimensions  {} × {}\nFile size  {} bytes\nTaken  {}\nGPS latitude  {}\nGPS longitude  {}\n\n{}",
        e.path.file_name().unwrap_or_default().to_string_lossy(),
        text(v, "Make"),
        text(v, "Model"),
        text(v, lens),
        text(v, "FocalLength"),
        text(v, "FNumber"),
        text(v, "ExposureTime"),
        text(v, "ISO"),
        text(v, "ImageWidth"),
        text(v, "ImageHeight"),
        text(v, "FileSize"),
        e.date_label(),
        text(v, "GPSLatitude"),
        text(v, "GPSLongitude"),
        e.path.display()
    )
}
/// Pair only an unambiguous RAW/JPEG with the same case-insensitive stem and folder.
pub fn pairs(entries: &[ImageEntry]) -> HashMap<PathBuf, PathBuf> {
    let mut groups: HashMap<(PathBuf, String), Vec<&ImageEntry>> = HashMap::new();
    for e in entries {
        if is_raw(&e.format) || matches!(e.format.as_str(), "JPEG" | "JPG") {
            groups
                .entry((
                    e.path.parent().unwrap_or(Path::new("")).to_owned(),
                    e.path
                        .file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_lowercase(),
                ))
                .or_default()
                .push(e);
        }
    }
    let mut out = HashMap::new();
    for group in groups.values() {
        if group.len() == 2 {
            let raw = group.iter().find(|e| is_raw(&e.format));
            let jpg = group
                .iter()
                .find(|e| matches!(e.format.as_str(), "JPEG" | "JPG"));
            if let (Some(raw), Some(jpg)) = (raw, jpg) {
                out.insert(jpg.path.clone(), raw.path.clone());
                out.insert(raw.path.clone(), jpg.path.clone());
            }
        }
    }
    out
}

pub fn duration(entry: &ImageEntry) -> String {
    let Some(seconds) = entry.metadata["Duration"]
        .as_f64()
        .filter(|v| v.is_finite() && *v >= 0.)
    else {
        return String::new();
    };
    let seconds = seconds.round() as u64;
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}
pub fn source_label(entry: &ImageEntry) -> &'static str {
    match entry.source {
        "EXIF capture date" => "EXIF original",
        "EXIF digitized date" => "EXIF created",
        other => other,
    }
}
pub fn date_label(entry: &ImageEntry) -> String {
    entry
        .date
        .map(|date| {
            date.with_timezone(&chrono::Local)
                .format("%-d %b %Y, %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "Unknown date".into())
}
pub fn detail_rows(entry: &ImageEntry) -> Vec<(String, String)> {
    let value = &entry.metadata;
    let mut rows = Vec::new();
    if entry.video {
        let time = duration(entry);
        rows.push((
            "Duration".into(),
            if time.is_empty() { "—".into() } else { time },
        ));
    }
    rows.push((
        "Dimensions".into(),
        if value["ImageWidth"].is_null() || value["ImageHeight"].is_null() {
            "—".into()
        } else {
            format!(
                "{} × {}",
                text(value, "ImageWidth"),
                text(value, "ImageHeight")
            )
        },
    ));
    let codec = codec_label(entry);
    if !codec.is_empty() {
        rows.push(("Codec".into(), codec));
    }
    let size = value["FileSize"]
        .as_f64()
        .map(|n| {
            if n >= 1_000_000_000. {
                format!("{:.1} GB", n / 1_000_000_000.)
            } else if n >= 1_000_000. {
                format!("{:.1} MB", n / 1_000_000.)
            } else if n >= 1000. {
                format!("{:.0} KB", n / 1000.)
            } else {
                format!("{n:.0} bytes")
            }
        })
        .unwrap_or_else(|| "—".into());
    rows.extend([
        ("Size".into(), size),
        ("Captured".into(), date_label(entry)),
        ("Date source".into(), source_label(entry).into()),
    ]);
    let make = text(value, "Make");
    let model = text(value, "Model");
    let camera = if make == "—" || model.to_lowercase().starts_with(&make.to_lowercase()) {
        model
    } else if model == "—" {
        make
    } else {
        format!("{make} {model}")
    };
    rows.push(("Camera".into(), camera));
    if !entry.video {
        let lens = ["LensModel", "LensID", "Lens"]
            .into_iter()
            .find(|key| !value[*key].is_null())
            .unwrap_or("LensModel");
        rows.extend([
            ("Lens".into(), text(value, lens)),
            ("Focal length".into(), text(value, "FocalLength")),
            (
                "Aperture".into(),
                if value["FNumber"].is_null() {
                    "—".into()
                } else {
                    format!("f/{}", text(value, "FNumber"))
                },
            ),
            (
                "Shutter".into(),
                if value["ExposureTime"].is_null() {
                    "—".into()
                } else {
                    format!("{} s", text(value, "ExposureTime"))
                },
            ),
            ("ISO".into(), text(value, "ISO")),
        ]);
    }
    rows.push((
        "GPS".into(),
        if value["GPSLatitude"].is_null() && value["GPSLongitude"].is_null() {
            "—".into()
        } else {
            format!(
                "{}\n{}",
                text(value, "GPSLatitude"),
                text(value, "GPSLongitude")
            )
        },
    ));
    rows.push(("Path".into(), entry.path.to_string_lossy().into_owned()));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::library::{filter::*, records::*};
    use serde_json::json;
    fn e(name: &str, format: &str) -> ImageEntry {
        ImageEntry {
            path: name.into(),
            format: format.into(),
            orientation: 1,
            video: false,
            date: None,
            source: "Unknown",
            metadata: std::sync::Arc::new(Value::Null),
            file_size: None,
            mtime_ns: None,
        }
    }
    #[test]
    fn storage_modes_use_the_selected_source_and_share_only_rotation() {
        let file = json!({"Rating":-1});
        let local = json!({"rating":4,"rejected":false,"rotation":2});
        let embedded = Edit::from_values(&file, &local, true);
        assert!(embedded.rejected);
        assert_eq!(embedded.rating, 0);
        assert_eq!(embedded.rotation, 2);
        let json = Edit::from_values(&file, &local, false);
        assert!(!json.rejected);
        assert_eq!(json.rating, 4);
        assert!(Edit::from_values(&file, &Value::Null, false).rejected);
    }
    #[test]
    fn pairs_require_same_folder_and_one_of_each() {
        let p = pairs(&[
            e("/a/shot.RAF", "RAF"),
            e("/a/SHOT.jpg", "JPEG"),
            e("/b/shot.jpg", "JPEG"),
        ]);
        assert_eq!(p.len(), 2);
        assert_eq!(p[Path::new("/a/shot.RAF")], Path::new("/a/SHOT.jpg"));
        assert!(
            pairs(&[
                e("/a/s.RAF", "RAF"),
                e("/a/s.NEF", "NEF"),
                e("/a/s.JPG", "JPEG")
            ])
            .is_empty()
        );
    }
    #[test]
    fn validates_dates_and_filters_unknown_dates() {
        let f = Filter {
            from: "2024-01-01".into(),
            ..Default::default()
        };
        assert!(f.validate().is_ok());
        assert!(!f.matches(&e("s.jpg", "JPEG"), &Edit::default()));
        assert!(
            Filter {
                from: "bad".into(),
                ..f
            }
            .validate()
            .is_err()
        );
    }
    #[test]
    fn type_camera_rating_and_rejection_filters_compose() {
        let mut entry = e("/a/shot.NEF", "NEF");
        entry.metadata = std::sync::Arc::new(json!({
            "Model": "Nikon D850",
            "LensModel": "35mm f/1.4",
            "FileSize": 25_000_000,
            "ImageWidth": 6000,
            "ImageHeight": 4000,
            "GPSLatitude": 35.68,
            "GPSLongitude": 139.76
        }));
        let mut f = Filter {
            show_raw: true,
            camera: "Nikon D850".into(),
            lens: "35mm f/1.4".into(),
            format: "NEF".into(),
            rating: 4,
            size_min: Some(10_000_000),
            orientation: 1,
            gps_only: true,
            search: "shot nikon".into(),
            ..Default::default()
        };
        let edit = Edit {
            rating: 5,
            rejected: false,
            rotation: 0,
            added_at: None,
        };
        assert!(f.matches(&entry, &edit));
        // Exact rating mode
        f.rating_mode = 1;
        assert!(!f.matches(&entry, &edit));
        f.rating = 5;
        assert!(f.matches(&entry, &edit));
        // Switch media toggle to videos only -> no match
        f.show_raw = false;
        f.show_videos = true;
        assert!(!f.matches(&entry, &edit));
        // Multi-toggle videos + photos -> matches photo
        f.show_photos = true;
        assert!(f.matches(&entry, &edit));
        // Rejected modes
        f.rejected_mode = 2;
        assert!(!f.matches(&entry, &edit));
        assert!(f.matches(
            &entry,
            &Edit {
                rejected: true,
                ..edit
            }
        ));
        f.rejected_mode = 1;
        assert!(f.matches(&entry, &edit));
        assert!(!f.matches(
            &entry,
            &Edit {
                rejected: true,
                ..edit
            }
        ));
    }
    #[test]
    fn size_and_date_parsers_handle_units_and_formats() {
        assert_eq!(parse_size_bytes("").unwrap(), None);
        assert_eq!(parse_size_bytes("10").unwrap(), Some(10_000_000));
        assert_eq!(parse_size_bytes("10 MB").unwrap(), Some(10_000_000));
        assert_eq!(parse_size_bytes("500 kb").unwrap(), Some(500_000));
        assert_eq!(parse_size_bytes("1.5GB").unwrap(), Some(1_500_000_000));
        assert!(parse_size_bytes("nope").is_err());

        assert_eq!(normalize_date("02-11-2026").unwrap(), "2026-11-02");
        assert_eq!(normalize_date("2026-11-02").unwrap(), "2026-11-02");
        assert_eq!(normalize_date("  ").unwrap(), "");
        assert!(normalize_date("not-a-date").is_err());
    }
    #[test]
    fn camera_and_lens_dropdown_filters_match_exact_normalized_labels() {
        let mut r5 = e("/a/r5.CR3", "CR3");
        r5.metadata = std::sync::Arc::new(
            json!({"Make":"Canon", "Model":"Canon EOS R5", "LensModel":"RF 35mm f/1.8"}),
        );
        let mut r5_ii = e("/a/r5ii.CR3", "CR3");
        r5_ii.metadata = std::sync::Arc::new(
            json!({"Make":"Canon", "Model":"Canon EOS R5 Mark II", "LensModel":"RF 35mm f/1.8 Macro"}),
        );
        let mut fuji = e("/a/fuji.RAF", "RAF");
        fuji.metadata = std::sync::Arc::new(json!({"Make":"FUJIFILM", "Model":"X-S10"}));

        let f_r5 = Filter {
            camera: "Canon EOS R5".into(),
            ..Default::default()
        };
        assert!(f_r5.matches(&r5, &Edit::default()));
        assert!(!f_r5.matches(&r5_ii, &Edit::default()));

        let f_lens = Filter {
            lens: "RF 35mm f/1.8".into(),
            ..Default::default()
        };
        assert!(f_lens.matches(&r5, &Edit::default()));
        assert!(!f_lens.matches(&r5_ii, &Edit::default()));

        assert!(
            Filter {
                camera: " fujifilm x-s10 ".into(),
                ..Default::default()
            }
            .matches(&fuji, &Edit::default())
        );
        assert!(
            !Filter {
                camera: "FUJIFILM".into(),
                ..Default::default()
            }
            .matches(&fuji, &Edit::default())
        );
    }
    #[test]
    fn inspector_formats_metadata_and_missing_values() {
        let mut entry = e("/a/test.jpg", "JPEG");
        entry.metadata = std::sync::Arc::new(
            json!({"Make":"Nikon", "Model":"Nikon D850", "ImageWidth":8256,
            "ImageHeight":5504, "FileSize":12400000, "FNumber":2.8, "ExposureTime":"1/250"}),
        );
        let rows: std::collections::HashMap<_, _> = detail_rows(&entry).into_iter().collect();
        assert_eq!(rows["Camera"], "Nikon D850");
        assert_eq!(rows["Dimensions"], "8256 × 5504");
        assert_eq!(rows["Codec"], "JPEG");
        assert_eq!(rows["Size"], "12.4 MB");
        assert_eq!(rows["Aperture"], "f/2.8");
        assert_eq!(rows["Shutter"], "1/250 s");
        assert_eq!(rows["Lens"], "—");
        assert_eq!(rows["GPS"], "—");
        assert_eq!(rows["Path"], "/a/test.jpg");
    }
    #[test]
    fn video_duration_handles_hours_rounding_and_missing_metadata() {
        let mut entry = e("/a/clip.mp4", "MP4");
        assert_eq!(duration(&entry), "");
        for (seconds, expected) in [(0., "0:00"), (59.8, "1:00"), (3661., "1:01:01"), (-1., "")] {
            entry.metadata = std::sync::Arc::new(json!({"Duration":seconds}));
            assert_eq!(duration(&entry), expected);
        }
    }
    #[test]
    fn date_added_is_persistent_and_does_not_replace_existing_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("added").join("file");
        let first = first_seen(&path).unwrap();
        assert_eq!(first_seen(&path), Some(first));
        std::fs::write(&path, "123456").unwrap();
        assert_eq!(first_seen(&path), Some(123456));
        std::fs::write(&path, "invalid").unwrap();
        assert_eq!(first_seen(&path), None);
    }
    #[test]
    fn dimension_filters_support_independent_axes_operators_and_chips() {
        assert_eq!(parse_px("", "Width").unwrap(), None);
        assert_eq!(parse_px("1920", "Width").unwrap(), Some(1920));
        assert_eq!(parse_px("1080 px", "Height").unwrap(), Some(1080));
        assert!(parse_px("0", "Width").is_err());
        assert!(parse_px("-10", "Width").is_err());
        assert!(parse_px("abc", "Width").is_err());

        let mut hd = e("/a/hd.jpg", "JPEG");
        hd.metadata = std::sync::Arc::new(json!({"ImageWidth": 1920, "ImageHeight": 1080}));
        let mut rotated = e("/a/rot.jpg", "JPEG");
        rotated.orientation = 6; // swaps 1920x1080 -> 1080x1920 display
        rotated.metadata = std::sync::Arc::new(json!({"ImageWidth": 1920, "ImageHeight": 1080}));
        let unknown = e("/a/unknown.jpg", "JPEG");

        // Exact both axes
        let exact = Filter {
            width_op: 0,
            width_px: Some(1920),
            height_op: 0,
            height_px: Some(1080),
            ..Default::default()
        };
        assert!(exact.matches(&hd, &Edit::default()));
        assert!(!exact.matches(&rotated, &Edit::default()));
        assert!(!exact.matches(&unknown, &Edit::default()));
        assert_eq!(exact.drawer_filter_count(), 1);
        assert_eq!(
            exact.chips(0),
            vec![("dimensions".into(), "1920 × 1080px".into())]
        );

        // Width-only <= 1200 matches rotated (width=1080) but not hd (width=1920)
        let narrow = Filter {
            width_op: 1,
            width_px: Some(1200),
            ..Default::default()
        };
        assert!(!narrow.matches(&hd, &Edit::default()));
        assert!(narrow.matches(&rotated, &Edit::default()));
        assert_eq!(
            narrow.chips(0),
            vec![("dimensions".into(), "W ≤ 1200px".into())]
        );

        // Independent operators: W >= 1000 and H <= 1200
        let mixed = Filter {
            width_op: 2,
            width_px: Some(1000),
            height_op: 1,
            height_px: Some(1200),
            ..Default::default()
        };
        assert!(mixed.matches(&hd, &Edit::default()));
        assert!(!mixed.matches(&rotated, &Edit::default()));
        assert_eq!(
            mixed.chips(0),
            vec![("dimensions".into(), "W ≥ 1000 × H ≤ 1200px".into())]
        );

        // Single-axis filter succeeds even when the other axis metadata is missing
        let mut width_only_entry = e("/a/w_only.jpg", "JPEG");
        width_only_entry.metadata = std::sync::Arc::new(json!({"ImageWidth": 1920}));
        let exact_w = Filter {
            width_op: 0,
            width_px: Some(1920),
            ..Default::default()
        };
        assert!(exact_w.matches(&width_only_entry, &Edit::default()));

        let mut rotated_height_only = e("/a/rot_h_only.jpg", "JPEG");
        rotated_height_only.orientation = 6; // raw ImageHeight maps to display width
        rotated_height_only.metadata = std::sync::Arc::new(json!({"ImageHeight": 1920}));
        assert!(exact_w.matches(&rotated_height_only, &Edit::default()));
    }

    #[test]
    fn codec_filter_distinguishes_video_and_photo_codecs_beyond_extension() {
        let mut h264_mp4 = e("/a/clip1.mp4", "MP4");
        h264_mp4.video = true;
        h264_mp4.metadata = std::sync::Arc::new(json!({"CompressorID": "avc1"}));

        let mut hevc_mp4 = e("/a/clip2.mp4", "MP4");
        hevc_mp4.video = true;
        hevc_mp4.metadata = std::sync::Arc::new(json!({"CompressorID": "hvc1"}));

        let mut prores_mov = e("/a/clip3.mov", "MOV");
        prores_mov.video = true;
        prores_mov.metadata = std::sync::Arc::new(
            json!({"CompressorID": "apch", "CompressorName": "Apple ProRes 422 HQ"}),
        );

        let mut heic_photo = e("/a/photo.heic", "HEIC");
        heic_photo.metadata = std::sync::Arc::new(json!({"MajorBrand": "heic"}));

        let mut avif_photo = e("/a/photo.avif", "AVIF");
        avif_photo.metadata = std::sync::Arc::new(json!({"MajorBrand": "avif"}));

        let mut tiff_lzw = e("/a/scan.tiff", "TIFF");
        tiff_lzw.metadata = std::sync::Arc::new(json!({"IFD0:Compression": "LZW"}));

        let mut cr3_raw = e("/a/raw.cr3", "CR3");
        cr3_raw.metadata = std::sync::Arc::new(
            json!({"IFD0:Compression": "JPEG (old-style)", "CompressorID": "CRAW"}),
        );

        assert_eq!(codec_label(&h264_mp4), "H.264");
        assert_eq!(codec_label(&hevc_mp4), "HEVC (H.265)");
        assert_eq!(codec_label(&prores_mov), "ProRes");
        assert_eq!(codec_label(&heic_photo), "HEVC (H.265)");
        assert_eq!(codec_label(&avif_photo), "AV1");
        assert_eq!(codec_label(&tiff_lzw), "TIFF (LZW)");
        assert_eq!(codec_label(&cr3_raw), "CR3");

        let opts = codec_options(&[
            h264_mp4.clone(),
            hevc_mp4.clone(),
            prores_mov.clone(),
            heic_photo.clone(),
            avif_photo.clone(),
            tiff_lzw.clone(),
            cr3_raw.clone(),
        ]);
        assert_eq!(
            opts,
            vec![
                "All codecs",
                "AV1",
                "CR3",
                "H.264",
                "HEVC (H.265)",
                "ProRes",
                "TIFF (LZW)"
            ]
        );

        let hevc_only = Filter {
            codec: "HEVC (H.265)".into(),
            ..Default::default()
        };
        assert!(!hevc_only.matches(&h264_mp4, &Edit::default()));
        assert!(hevc_only.matches(&hevc_mp4, &Edit::default()));
        assert!(hevc_only.matches(&heic_photo, &Edit::default()));
        assert_eq!(hevc_only.drawer_filter_count(), 1);
        assert_eq!(
            hevc_only.chips(0),
            vec![("codec".into(), "HEVC (H.265)".into())]
        );

        // Combining Videos toggle + HEVC codec selects only HEVC videos (not HEIC photos)
        let hevc_videos = Filter {
            show_videos: true,
            codec: "HEVC (H.265)".into(),
            ..Default::default()
        };
        assert!(hevc_videos.matches(&hevc_mp4, &Edit::default()));
        assert!(!hevc_videos.matches(&heic_photo, &Edit::default()));
        assert!(!hevc_videos.matches(&h264_mp4, &Edit::default()));

        // Quick search also matches codec labels
        let search_prores = Filter {
            search: "prores".into(),
            ..Default::default()
        };
        assert!(search_prores.matches(&prores_mov, &Edit::default()));
        assert!(!search_prores.matches(&h264_mp4, &Edit::default()));
    }
}
