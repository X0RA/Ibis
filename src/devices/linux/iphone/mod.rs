mod library;
pub mod previews;

pub use library::Library;

use gio::{Cancellable, File, glib, prelude::*};
use std::{cell::RefCell, rc::Rc};

use super::gvfs;
use crate::devices::DeviceLocator;

fn normalized_serial(serial: &str) -> String {
    serial.replace('-', "").to_ascii_lowercase()
}

pub fn matches_uri(uri: &str, serial: &str) -> bool {
    if serial.is_empty() {
        return false;
    }
    let Some(location) = uri.strip_prefix("afc://") else {
        return false;
    };
    let authority = location.split('/').next().unwrap_or_default();
    let (host, port) = authority.split_once(':').unwrap_or((authority, "1"));
    port == "1" && normalized_serial(host) == normalized_serial(serial)
}

fn root(serial: &str) -> Option<File> {
    let serial = serial.replace('-', "");
    if serial.is_empty() || !serial.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let udid = if serial.len() == 24 {
        format!("{}-{}", &serial[..8], &serial[8..])
    } else {
        serial
    };
    Some(File::for_uri(&format!("afc://{udid}/")))
}

fn mount(root: &File, cancel: &Cancellable) -> gvfs::IoResult<()> {
    let context = glib::MainContext::ref_thread_default();
    let main_loop = glib::MainLoop::new(Some(&context), false);
    let result = Rc::new(RefCell::new(None));
    let result_callback = result.clone();
    let callback_loop = main_loop.clone();
    root.mount_enclosing_volume(
        gio::MountMountFlags::NONE,
        Some(&gio::MountOperation::new()),
        Some(cancel),
        move |value| {
            *result_callback.borrow_mut() = Some(value);
            callback_loop.quit();
        },
    );
    main_loop.run();
    let mount_result = result
        .borrow_mut()
        .take()
        .ok_or("iPhone connection did not complete")?;
    if let Err(error) = mount_result
        && !error.matches(gio::IOErrorEnum::AlreadyMounted)
    {
        return Err(error.into());
    }
    gvfs::check_cancelled(cancel)
}

pub fn resolve(device: &DeviceLocator, cancel: &Cancellable) -> gvfs::IoResult<File> {
    if gio::Vfs::default()
        .supported_uri_schemes()
        .iter()
        .any(|scheme| scheme == "afc")
        && let Some(root) = root(&device.serial)
    {
        mount(&root, cancel)?;
        return Ok(root.child("DCIM"));
    }
    // Retain the PTP fallback for systems without a working AFC backend.
    gvfs::resolve_volume(device, cancel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_volume_matching_handles_udids_and_excludes_app_documents() {
        let serial = "00008110001170313652801E";
        assert!(matches_uri("afc://00008110-001170313652801e/", serial));
        assert!(matches_uri("afc://00008110-001170313652801E:1/", serial));
        assert!(!matches_uri("afc://00008110-001170313652801E:3/", serial));
        assert!(!matches_uri("afc://00008110-001170313652801F/", serial));
        assert!(!matches_uri("afc://another-phone/", ""));
        assert_eq!(
            root(serial).unwrap().uri(),
            "afc://00008110-001170313652801E/"
        );
        assert_eq!(
            root("00008110-001170313652801E").unwrap().uri(),
            "afc://00008110-001170313652801E/"
        );
        assert!(root("").is_none());
        assert!(root("invalid/serial").is_none());
    }
}
