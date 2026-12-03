//! External ExifTool CLI adapter for batch metadata fallback and XMP rating writes.
use serde_json::Value;
use std::{
    io,
    path::{Path, PathBuf},
};

pub fn read_batch(paths: &[PathBuf]) -> io::Result<(Vec<Value>, Vec<String>)> {
    let mut warnings = Vec::new();
    #[cfg(windows)]
    let paths: Vec<_> = paths
        .iter()
        .filter(|path| {
            if path
                .to_str()
                .is_some_and(|name| !name.contains(['\r', '\n']))
            {
                true
            } else {
                warnings.push(format!(
                    "Skipping {}: filename cannot be passed to ExifTool as a UTF-8 line",
                    path.display()
                ));
                false
            }
        })
        .collect();
    if paths.is_empty() {
        return Ok((Vec::new(), warnings));
    }
    let output = crate::runtime::exiftool_output(
        crate::runtime::tool("exiftool")
            .args([
                "-json",
                "-G1",
                "-a",
                "-charset",
                "filename=UTF8",
                "-Make",
                "-Model",
                "-LensModel",
                "-LensID",
                "-Lens",
                "-FocalLength",
                "-FNumber",
                "-ExposureTime",
                "-ISO",
                "-ImageWidth",
                "-ImageHeight",
                "-FileSize#",
                "-Duration#",
                "-GPSLatitude",
                "-GPSLongitude",
                "-Rating",
                "-XMP-xmp:Rating",
                "-MIMEType",
                "-FileType",
                "-MajorBrand#",
                "-CompatibleBrands",
                "-CompressorID",
                "-CompressorName",
                "-VideoCodecID",
                "-VideoCodec",
                "-VideoEncoding",
                "-CodecID",
                "-Compression",
                "-Orientation#",
                "-SubSecDateTimeOriginal",
                "-DateTimeOriginal",
                "-SubSecCreateDate",
                "-CreateDate",
                "-OffsetTimeOriginal",
                "-OffsetTimeDigitized",
            ])
            .args(paths),
    )
    .map_err(|error| {
        #[cfg(windows)]
        let message =
            format!("Could not run ExifTool. Reinstall Ibis to restore its bundled tools: {error}");
        #[cfg(not(windows))]
        let message = format!("Could not run ExifTool. Install exiftool to scan images: {error}");
        io::Error::new(error.kind(), message)
    })?;
    let records: Vec<Value> = serde_json::from_slice(&output.stdout)
        .map_err(|error| io::Error::other(format!("Invalid ExifTool response: {error}")))?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if !message.is_empty() {
            warnings.push(message);
        }
    }
    Ok((records, warnings))
}

/// Write only XMP Rating. ExifTool performs its normal temporary-file replacement;
/// -P preserves capture-date fallbacks based on the file modification time.
pub fn write_rating(path: &Path, rating: i32) -> Result<(), String> {
    if !(-1..=5).contains(&rating) {
        return Err("Invalid rating".into());
    }
    let path = crate::paths::canonicalize(path).map_err(|e| e.to_string())?;
    if std::fs::metadata(&path)
        .map_err(|e| e.to_string())?
        .permissions()
        .readonly()
    {
        return Err("The file is read-only".into());
    }
    let output = crate::runtime::exiftool_output(
        crate::runtime::tool("exiftool")
            .args(["-overwrite_original", "-P", "-charset", "filename=UTF8"])
            .arg(format!("-XMP-xmp:Rating={rating}"))
            .arg("--")
            .arg(&path),
    )
    .map_err(|e| format!("Could not run ExifTool: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "Metadata was not saved: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let verify = crate::runtime::exiftool_output(
        crate::runtime::tool("exiftool")
            .args([
                "-json",
                "-n",
                "-charset",
                "filename=UTF8",
                "-XMP-xmp:Rating",
                "--",
            ])
            .arg(&path),
    )
    .map_err(|e| e.to_string())?;
    let records: Value = serde_json::from_slice(&verify.stdout).map_err(|e| e.to_string())?;
    if !verify.status.success() || records[0]["Rating"].as_f64() != Some(rating as f64) {
        return Err("Could not verify the embedded rating after writing".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_stars_rejection_and_unrated_without_changing_pixels() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("photo.jpg");
        std::fs::copy(crate::test_image("common/sample.jpg"), &path).unwrap();
        let before = image::open(&path).unwrap().to_rgb8();
        for rating in [4, -1, 0, 5] {
            write_rating(&path, rating).unwrap();
            assert_eq!(image::open(&path).unwrap().to_rgb8(), before);
            let report = crate::media::scan(d.path()).unwrap();
            assert_eq!(
                report.images[0].metadata["Rating"].as_i64(),
                Some(rating as i64)
            );
        }
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
        let unsupported = d.path().join("bad.txt");
        std::fs::write(&unsupported, "unchanged").unwrap();
        assert!(write_rating(&unsupported, 3).is_err());
        assert_eq!(std::fs::read_to_string(unsupported).unwrap(), "unchanged");
    }
}
