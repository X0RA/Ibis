//! Embedded metadata copy (ExifTool) and filesystem timestamp preservation.
use super::{PhotoFormat, VideoContainer};
#[cfg(target_os = "macos")]
use std::time::SystemTime;
use std::{fs, path::Path};

/// Copies embedded EXIF/XMP/IPTC/GPS metadata from `src` to `dst` photo using ExifTool.
///
/// Safety guarantees:
/// - Strips legacy embedded JPEG thumbnails/previews (`ThumbnailImage`, `PreviewImage`, `JpgFromRaw`)
///   so small compressed AVIF/WebP/JXL outputs aren't bloated.
/// - Resets both EXIF and XMP orientation to Normal (`1`) since decoded pixels are already upright.
/// - Excludes source wide-gamut ICC profile when pixels were converted to sRGB.
/// - Updates `ExifImageWidth`/`ExifImageHeight` when the image was resized.
pub fn copy_photo_metadata(
    src: &Path,
    dst: &Path,
    target_format: PhotoFormat,
    output_dims: (u32, u32),
    resized: bool,
    lossless_jpeg_transcoded: bool,
    preserve_source_icc: bool,
) -> Result<(), String> {
    if lossless_jpeg_transcoded {
        // JxlEncoderStoreJPEGMetadata already embedded the exact JPEG metadata boxes.
        return Ok(());
    }

    if let (Some(src_str), Some(dst_str)) = (
        crate::media::metadata::exiftool::stay_open_safe_path(src),
        crate::media::metadata::exiftool::stay_open_safe_path(dst),
    ) {
        let mut args: Vec<String> = vec![
            "-overwrite_original".into(),
            "-m".into(),
            "-TagsFromFile".into(),
            src_str,
            "-all:all".into(),
            "--ThumbnailImage".into(),
            "--PreviewImage".into(),
            "--JpgFromRaw".into(),
            "-EXIF:Orientation#=1".into(),
            "-XMP-tiff:Orientation#=1".into(),
            "-Orientation#=1".into(),
        ];
        if !preserve_source_icc {
            args.push("--ICC_Profile".into());
            args.push("-EXIF:ColorSpace=sRGB".into());
            args.push("-InteropIndex=R98".into());
        }
        let _ = resized;
        if output_dims.0 > 0 && output_dims.1 > 0 {
            args.push(format!("-ExifImageWidth={}", output_dims.0));
            args.push(format!("-ExifImageHeight={}", output_dims.1));
        }
        let _ = target_format;
        args.push(dst_str);
        if let Ok((stdout, stderr)) = crate::media::metadata::exiftool::run_stay_open_write(&args) {
            let trimmed = stderr.trim();
            let stdout_str = String::from_utf8_lossy(&stdout);
            let updated_ok = stdout_str.contains("1 image files updated")
                || stdout_str.contains("1 image files unchanged");
            if trimmed.contains("Error:")
                || stdout_str.contains("weren't updated due to errors")
                || !updated_ok
            {
                return Err(format!(
                    "Metadata copy failed: {}",
                    if trimmed.is_empty() {
                        stdout_str.trim()
                    } else {
                        trimmed
                    }
                ));
            }
            return Ok(());
        }
    }

    let mut cmd = crate::runtime::tool("exiftool");
    cmd.args([
        "-overwrite_original",
        "-charset",
        "filename=UTF8",
        "-m",
        "-TagsFromFile",
    ])
    .arg(src)
    .args([
        "-all:all",
        "--ThumbnailImage",
        "--PreviewImage",
        "--JpgFromRaw",
        "-EXIF:Orientation#=1",
        "-XMP-tiff:Orientation#=1",
        "-Orientation#=1",
    ]);
    if !preserve_source_icc {
        cmd.args([
            "--ICC_Profile",
            "-EXIF:ColorSpace=sRGB",
            "-InteropIndex=R98",
        ]);
    }

    // Always sync EXIF dimensions with actual encoded pixels so both resizes and
    // 90°/270° orientation baking never leave swapped or stale dimensions behind.
    let _ = resized;
    if output_dims.0 > 0 && output_dims.1 > 0 {
        cmd.arg(format!("-ExifImageWidth={}", output_dims.0))
            .arg(format!("-ExifImageHeight={}", output_dims.1));
    }

    // PNG does not use EXIF orientation the same way, and some formats emit warnings
    // for unsupported MakerNotes; `-m` ignores minor warnings while keeping real errors.
    let _ = target_format;
    cmd.arg("--").arg(dst);

    let output = crate::runtime::exiftool_output(&mut cmd)
        .map_err(|e| format!("Could not run ExifTool to preserve metadata: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("Metadata copy failed: {stderr}"));
    }
    Ok(())
}

/// Optional QuickTime/Keys follow-up copy for MP4/MOV video outputs (MKV/WebM are not
/// writable by ExifTool and rely on FFmpeg's `-map_metadata 0`).
pub fn copy_video_metadata(
    src: &Path,
    dst: &Path,
    container: VideoContainer,
) -> Result<(), String> {
    if !container.supports_exiftool_write() {
        return Ok(());
    }
    if let (Some(src_str), Some(dst_str)) = (
        crate::media::metadata::exiftool::stay_open_safe_path(src),
        crate::media::metadata::exiftool::stay_open_safe_path(dst),
    ) {
        let args: Vec<String> = vec![
            "-overwrite_original".into(),
            "-m".into(),
            "-api".into(),
            "LargeFileSupport=1".into(),
            "-TagsFromFile".into(),
            src_str,
            "-Keys:All".into(),
            "-QuickTime:CreateDate".into(),
            "-QuickTime:CreationDate".into(),
            "-QuickTime:GPSCoordinates".into(),
            "-UserData:GPSCoordinates".into(),
            dst_str,
        ];
        if let Ok((stdout, stderr)) = crate::media::metadata::exiftool::run_stay_open_write(&args) {
            let trimmed = stderr.trim();
            let stdout_str = String::from_utf8_lossy(&stdout);
            let completed = stdout_str.contains("image files updated")
                || stdout_str.contains("image files unchanged");
            if trimmed.contains("Error:")
                || stdout_str.contains("weren't updated due to errors")
                || (!completed && !trimmed.is_empty())
            {
                return Err(format!(
                    "Video metadata copy warning: {}",
                    if trimmed.is_empty() {
                        stdout_str.trim()
                    } else {
                        trimmed
                    }
                ));
            }
            return Ok(());
        }
    }
    let mut cmd = crate::runtime::tool("exiftool");
    cmd.args([
        "-overwrite_original",
        "-charset",
        "filename=UTF8",
        "-m",
        "-api",
        "LargeFileSupport=1",
        "-TagsFromFile",
    ])
    .arg(src)
    .args([
        "-Keys:All",
        "-QuickTime:CreateDate",
        "-QuickTime:CreationDate",
        "-QuickTime:GPSCoordinates",
        "-UserData:GPSCoordinates",
        "--",
    ])
    .arg(dst);

    let output = crate::runtime::exiftool_output(&mut cmd)
        .map_err(|e| format!("Could not run ExifTool for video metadata: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        // Missing QuickTime tags on non-Apple sources is normal; ignore "0 image files updated"
        // when stdout indicates no writable tags were found.
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !stdout.contains("0 image files updated") && !stderr.is_empty() {
            return Err(format!("Video metadata copy warning: {stderr}"));
        }
    }
    Ok(())
}

/// Copies filesystem timestamps (`mtime`, plus macOS birth time when supported) from `src` to `dst`.
/// Always call this *last*, after any ExifTool writes, so timestamps stay exact.
pub fn preserve_timestamps(src: &Path, dst: &Path) -> Result<(), String> {
    let meta = fs::metadata(src).map_err(|e| format!("Could not read source timestamps: {e}"))?;
    let modified = meta.modified().ok();
    let accessed = meta.accessed().ok();
    let created = meta.created().ok();

    if let Some(mtime) = modified {
        let mut times = fs::FileTimes::new().set_modified(mtime);
        if let Some(atime) = accessed {
            times = times.set_accessed(atime);
        }
        let file = fs::OpenOptions::new()
            .write(true)
            .open(dst)
            .map_err(|e| format!("Could not open output to set timestamps: {e}"))?;
        file.set_times(times)
            .map_err(|e| format!("Could not preserve modification time: {e}"))?;
    }

    #[cfg(target_os = "macos")]
    if let Some(btime) = created {
        let _ = set_macos_birthtime(dst, btime);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = created;

    Ok(())
}

#[cfg(target_os = "macos")]
fn set_macos_birthtime(path: &Path, created: SystemTime) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::time::UNIX_EPOCH;

    let dur = created
        .duration_since(UNIX_EPOCH)
        .map_err(|_| std::io::Error::other("pre-epoch birth time"))?;
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in path"))?;

    #[repr(C)]
    struct AttrList {
        bitmapcount: u16,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }
    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const ATTR_CMN_CRTIME: u32 = 0x0000_0200;

    unsafe extern "C" {
        fn setattrlist(
            path: *const libc::c_char,
            attrlist: *mut AttrList,
            attrbuf: *mut libc::c_void,
            attrbufsize: libc::size_t,
            options: libc::c_ulong,
        ) -> libc::c_int;
    }

    let mut list = AttrList {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: ATTR_CMN_CRTIME,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut ts = libc::timespec {
        tv_sec: dur.as_secs() as libc::time_t,
        tv_nsec: dur.subsec_nanos() as libc::c_long,
    };
    let rc = unsafe {
        setattrlist(
            cpath.as_ptr(),
            &mut list,
            (&mut ts as *mut libc::timespec).cast(),
            std::mem::size_of::<libc::timespec>(),
            0,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{
        ExifDecoder, ScanFilter,
        decoder::Cancellation,
        encode::{PhotoConfig, SpeedPreset, photo},
    };
    use std::sync::{Arc, atomic::AtomicU64};

    #[test]
    fn preserves_exif_dates_camera_and_orientation_across_formats() {
        let src = crate::test_image("tagged/test_jpg.jpg");
        if !src.is_file() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let entry = crate::media::inspect_file(&src, ExifDecoder::Auto, false);
        let orig_make = entry.metadata["Make"].as_str().map(str::to_string);
        let orig_date = entry.date;
        let cancel = Cancellation {
            generation: Arc::new(AtomicU64::new(0)),
            id: 0,
        };

        for format in [
            PhotoFormat::Jpeg,
            PhotoFormat::Webp,
            PhotoFormat::Avif,
            PhotoFormat::Jxl,
            PhotoFormat::Png,
        ] {
            let cfg = PhotoConfig {
                format,
                quality: 80,
                speed: SpeedPreset::Fast,
                jxl_lossless_jpeg: false,
                ..PhotoConfig::default()
            };
            let encoded = photo::encode_entry(&entry, 0, &cfg, true, &cancel).unwrap();
            let dst = dir.path().join(format!("out.{}", format.extension()));
            fs::write(&dst, &encoded.bytes).unwrap();
            copy_photo_metadata(
                &src,
                &dst,
                format,
                (encoded.width, encoded.height),
                encoded.resized,
                encoded.lossless_jpeg_transcoded,
                encoded.preserved_high_bit_depth,
            )
            .unwrap_or_else(|e| panic!("metadata copy failed for {format:?}: {e}"));
            preserve_timestamps(&src, &dst).unwrap();

            // Verify with both Auto (exiftool-rs + fallback) and ExifTool directly per AGENTS.md.
            for decoder_kind in [ExifDecoder::Auto, ExifDecoder::Exiftool] {
                let report = crate::media::scan_depth_with_progress(
                    dir.path(),
                    false,
                    decoder_kind,
                    ScanFilter::MagicBytes,
                    |_, _| {},
                )
                .unwrap();
                let found = report
                    .images
                    .iter()
                    .find(|i| i.path.file_name() == dst.file_name())
                    .unwrap_or_else(|| {
                        panic!("missing converted {format:?} under {decoder_kind:?}")
                    });
                assert_eq!(
                    found.orientation, 1,
                    "{format:?} under {decoder_kind:?} must have orientation 1"
                );
                if let Some(ref make) = orig_make {
                    assert_eq!(
                        found.metadata["Make"].as_str(),
                        Some(make.as_str()),
                        "{format:?} under {decoder_kind:?} lost Make"
                    );
                }
                if orig_date.is_some() {
                    assert_eq!(
                        found.date, orig_date,
                        "{format:?} under {decoder_kind:?} lost capture date"
                    );
                }
            }
            let _ = fs::remove_file(&dst);
        }
    }
}
