use super::gvfs::IoResult;
use gio::{Cancellable, glib};

pub fn matches_uri(uri: &str, serial: &str) -> bool {
    !serial.is_empty()
        && uri.starts_with("gphoto2://")
        && uri
            .to_ascii_lowercase()
            .contains(&serial.to_ascii_lowercase())
}

// GIO allows a null MIME-type output; gvfs-gphoto2 uses it for camera previews.
pub fn load_preview_icon(
    icon: &gio::LoadableIcon,
    cancel: &Cancellable,
) -> IoResult<gio::InputStream> {
    use glib::translate::{ToGlibPtr, from_glib_full};
    let mut error = std::ptr::null_mut();
    let stream = unsafe {
        gio::ffi::g_loadable_icon_load(
            icon.to_glib_none().0,
            256,
            std::ptr::null_mut(),
            cancel.to_glib_none().0,
            &mut error,
        )
    };
    if !error.is_null() {
        let error: glib::Error = unsafe { from_glib_full(error) };
        return Err(error.into());
    }
    if stream.is_null() {
        return Err("Device did not provide a preview stream".into());
    }
    Ok(unsafe { from_glib_full(stream) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gio::prelude::*;

    #[test]
    fn preview_icon_load_does_not_require_a_mime_type() {
        let bytes = glib::Bytes::from_static(b"preview bytes");
        let icon = gio::BytesIcon::new(&bytes).upcast::<gio::LoadableIcon>();
        let stream = load_preview_icon(&icon, &Cancellable::new()).unwrap();
        let loaded = stream.read_bytes(32, gio::Cancellable::NONE).unwrap();
        assert_eq!(loaded.as_ref(), b"preview bytes");
        stream.close(gio::Cancellable::NONE).unwrap();
    }
}
