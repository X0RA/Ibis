//! Preview loading shared by device backends, using the `image` crate (no gdk-pixbuf).
use super::{IoResult, check_cancelled};
use crate::devices::{
    Item, cache,
    linux::{camera, iphone},
};
use gio::{Cancellable, File, FileQueryInfoFlags, prelude::*};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, metadata::Orientation};
use std::{
    fs,
    io::Cursor,
    path::{Path, PathBuf},
};

fn read_preview(stream: gio::InputStream, cancel: &Cancellable) -> IoResult<DynamicImage> {
    let result: IoResult<Vec<u8>> = (|| {
        let mut bytes = Vec::new();
        loop {
            let chunk = stream.read_bytes(64 * 1024, Some(cancel))?;
            if chunk.is_empty() {
                break;
            }
            if bytes.len() + chunk.len() > 16 * 1024 * 1024 {
                return Err("Device preview is too large".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    })();
    let _ = stream.close(gio::Cancellable::NONE);
    check_cancelled(cancel)?;
    let bytes = result?;
    let reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);
    Ok(img)
}

fn read_first(candidates: &[File], cancel: &Cancellable) -> IoResult<Option<DynamicImage>> {
    for candidate in candidates {
        check_cancelled(cancel)?;
        if let Ok(stream) = candidate.read(Some(cancel))
            && let Ok(img) = read_preview(stream.upcast(), cancel)
        {
            return Ok(Some(img));
        }
    }
    check_cancelled(cancel)?;
    Ok(None)
}

pub fn thumbnail(item: &Item, cache_dir: &Path, cancel: &Cancellable) -> IoResult<Option<PathBuf>> {
    check_cancelled(cancel)?;
    let target = cache_dir.join(format!("{}.png", cache::key(item)));
    if target.is_file() {
        return Ok(Some(target));
    }
    let file = File::for_uri(&item.uri);
    let info = file.query_info(
        "preview::icon,thumbnail::path,thumbnail::is-valid",
        FileQueryInfoFlags::NONE,
        Some(cancel),
    )?;
    let stream = if let Some(icon) = info
        .attribute_object("preview::icon")
        .and_then(|object| object.downcast::<gio::LoadableIcon>().ok())
    {
        Some(camera::load_preview_icon(&icon, cancel)?)
    } else if info.boolean("thumbnail::is-valid") {
        info.attribute_byte_string("thumbnail::path")
            .map(|path| File::for_path(path.as_str()).read(Some(cancel)))
            .transpose()?
            .map(|stream| stream.upcast::<gio::InputStream>())
    } else {
        None
    };
    let img = match stream {
        Some(stream) => Some(read_preview(stream, cancel)?),
        None => read_first(&iphone::previews::candidates(&file), cancel)?,
    };
    let Some(img) = img else {
        return Ok(None);
    };
    let resized = if img.width() > 256 || img.height() > 192 {
        img.thumbnail(256, 192)
    } else {
        img
    };
    check_cancelled(cancel)?;
    let partial = cache::PartialFile::new(&target);
    resized.save_with_format(&partial.0, ImageFormat::Png)?;
    fs::rename(&partial.0, &target)?;
    Ok(Some(target))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::Visibility;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn missing_preview_does_not_need_original_read_access() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.JPG");
        fs::write(&source, b"not an image").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o000)).unwrap();
        let item = Item {
            metadata: Default::default(),
            visibility: Visibility::Normal,
            uri: File::for_path(&source).uri().to_string(),
            name: "source.JPG".into(),
            video: false,
            size: 12,
            modified: 1,
            date: String::new(),
        };
        assert!(
            thumbnail(&item, dir.path(), &Cancellable::new())
                .unwrap()
                .is_none()
        );
    }
}
