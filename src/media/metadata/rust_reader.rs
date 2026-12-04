//! In-process metadata extraction. Errors are retried with the external ExifTool.
use serde_json::{Map, Value};
use std::{
    ops::Deref,
    path::Path,
    sync::{Condvar, Mutex, OnceLock},
};

pub struct Reader(exiftool_rs::ExifTool);

struct ReaderPoolState {
    idle: Vec<Reader>,
    created: usize,
}

struct ReaderPool {
    state: Mutex<ReaderPoolState>,
    available: Condvar,
    limit: usize,
}

impl ReaderPool {
    fn new(limit: usize) -> Self {
        Self {
            state: Mutex::new(ReaderPoolState {
                idle: Vec::with_capacity(limit),
                created: 0,
            }),
            available: Condvar::new(),
            limit: limit.max(1),
        }
    }

    fn acquire(&self) -> PooledReader {
        let mut guard = self.state.lock().unwrap();
        loop {
            if let Some(reader) = guard.idle.pop() {
                return PooledReader {
                    reader: Some(reader),
                };
            }
            if guard.created < self.limit {
                guard.created += 1;
                drop(guard);
                let reader = Reader::new();
                return PooledReader {
                    reader: Some(reader),
                };
            }
            guard = self.available.wait(guard).unwrap();
        }
    }

    fn release(&self, reader: Reader) {
        let mut guard = self.state.lock().unwrap();
        guard.idle.push(reader);
        self.available.notify_one();
    }
}

fn global_pool() -> &'static ReaderPool {
    static POOL: OnceLock<ReaderPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(2, 4);
        ReaderPool::new(workers)
    })
}

pub fn pool_size() -> usize {
    global_pool().limit
}

/// Borrowed warm `Reader` returned to the global pool when dropped.
pub struct PooledReader {
    reader: Option<Reader>,
}

impl Deref for PooledReader {
    type Target = Reader;

    fn deref(&self) -> &Self::Target {
        self.reader.as_ref().expect("PooledReader already released")
    }
}

impl Drop for PooledReader {
    fn drop(&mut self) {
        if let Some(reader) = self.reader.take() {
            global_pool().release(reader);
        }
    }
}

pub fn pooled() -> PooledReader {
    global_pool().acquire()
}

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
