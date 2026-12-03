//! In-process metadata extraction. Errors are retried with the external ExifTool.
use serde_json::{Map, Value};
use std::path::Path;

pub struct Reader(exiftool_rs::ExifTool);

impl Reader {
    pub fn new() -> Self {
        Self(exiftool_rs::ExifTool::with_options(exiftool_rs::Options {
            duplicates: true,
            requested_tags: TAGS.iter().map(|tag| (*tag).into()).collect(),
            ..Default::default()
        }))
    }

    pub fn read(&self, path: &Path) -> Result<Value, String> {
        let tags = self
            .0
            .extract_info(path)
            .map_err(|error| error.to_string())?;
        let mut record = Map::new();
        record.insert(
            "SourceFile".into(),
            Value::String(path.to_string_lossy().into_owned()),
        );
        for tag in tags {
            if tag.name == "Error" {
                return Err(tag.print_value);
            }
            let text = if matches!(
                tag.name.as_str(),
                "Orientation" | "FileSize" | "Duration" | "MajorBrand"
            ) {
                tag.raw_value.to_display_string()
            } else {
                tag.print_value
            };
            // Match ExifTool JSON's numeric scalars without turning textual tags
            // (camera models, dates, etc.) into JSON booleans or objects.
            let value = text
                .parse::<serde_json::Number>()
                .map(Value::Number)
                .unwrap_or(Value::String(text));
            record
                .entry(format!("{}:{}", tag.group.family1, tag.name))
                .or_insert(value);
        }
        Ok(Value::Object(record))
    }
}

const TAGS: &[&str] = &[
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
    "XMP-xmp:Rating",
    "MIMEType",
    "FileType",
    "MajorBrand",
    "CompatibleBrands",
    "CompressorID",
    "CompressorName",
    "VideoCodecID",
    "VideoCodec",
    "VideoEncoding",
    "CodecID",
    "Compression",
    "Orientation",
    "SubSecDateTimeOriginal",
    "DateTimeOriginal",
    "SubSecCreateDate",
    "CreateDate",
    "OffsetTimeOriginal",
    "OffsetTimeDigitized",
    "Error",
    "Warning",
];
