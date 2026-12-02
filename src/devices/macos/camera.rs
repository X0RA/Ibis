//! macOS USB camera (PTP/MTP) backend via Apple's ImageCaptureCore.framework.
use super::save_preview_bytes;
use crate::devices::{
    Device, Item, Message, Visibility,
    cache::{
        IoResult, PartialFile, format_date_from_unix, is_photo_ext, is_video_ext, key,
        preserve_modified,
    },
    transfer::CopyError,
};
use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    fs,
    path::{Path, PathBuf},
    ptr,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

#[repr(C)]
struct IbisICDevice {
    uuid: *mut c_char,
    name: *mut c_char,
    serial: *mut c_char,
    usb_vendor_id: c_int,
}

type IbisCancelFn = Option<unsafe extern "C" fn(*mut c_void) -> c_int>;
type IbisProgressFn = Option<unsafe extern "C" fn(u64, u64, *mut c_void)>;
type IbisScanProgressFn = Option<unsafe extern "C" fn(usize, *const c_char, *mut c_void)>;
type IbisMediaItemFn =
    Option<unsafe extern "C" fn(*const c_char, *const c_char, u64, u64, c_int, *mut c_void)>;

unsafe extern "C" {
    fn ibis_ic_free_string(s: *mut c_char);
    fn ibis_ic_free_bytes(buf: *mut u8);
    fn ibis_ic_free_devices(devices: *mut IbisICDevice, count: usize);

    fn ibis_ic_list_cameras(
        out_devices: *mut *mut IbisICDevice,
        out_count: *mut usize,
        out_err: *mut *mut c_char,
    ) -> c_int;

    fn ibis_ic_list_media(
        uuid: *const c_char,
        cancel_fn: IbisCancelFn,
        cancel_ctx: *mut c_void,
        scan_progress_fn: IbisScanProgressFn,
        scan_progress_ctx: *mut c_void,
        item_cb: IbisMediaItemFn,
        item_ctx: *mut c_void,
        out_err: *mut *mut c_char,
    ) -> c_int;

    fn ibis_ic_read_thumbnail(
        uuid: *const c_char,
        file_id: *const c_char,
        cancel_fn: IbisCancelFn,
        cancel_ctx: *mut c_void,
        out_bytes: *mut *mut u8,
        out_len: *mut usize,
        out_err: *mut *mut c_char,
    ) -> c_int;

    fn ibis_ic_copy_file(
        uuid: *const c_char,
        file_id: *const c_char,
        dest_path: *const c_char,
        cancel_fn: IbisCancelFn,
        cancel_ctx: *mut c_void,
        progress_cb: IbisProgressFn,
        progress_ctx: *mut c_void,
        out_err: *mut *mut c_char,
    ) -> c_int;
}

unsafe fn take_error(err_ptr: *mut c_char, fallback: &str) -> String {
    if err_ptr.is_null() {
        return fallback.to_owned();
    }
    let text = unsafe { CStr::from_ptr(err_ptr) }
        .to_string_lossy()
        .into_owned();
    unsafe { ibis_ic_free_string(err_ptr) };
    if text.is_empty() {
        fallback.to_owned()
    } else {
        text
    }
}

unsafe extern "C" fn cancel_trampoline(ctx: *mut c_void) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    let cancel = unsafe { &*(ctx as *const AtomicBool) };
    c_int::from(cancel.load(Ordering::Relaxed))
}

pub fn make_uri(uuid: &str, file_id: &str) -> String {
    format!("ic://{uuid}/{file_id}")
}

pub fn parse_uri(uri: &str) -> Option<(&str, &str)> {
    let rest = uri.strip_prefix("ic://")?;
    let (uuid, file_id) = rest.split_once('/')?;
    if uuid.is_empty() || file_id.is_empty() {
        return None;
    }
    Some((uuid, file_id))
}

pub fn discover(exclude_serials: &[String]) -> Vec<Device> {
    let mut ptr_devices: *mut IbisICDevice = ptr::null_mut();
    let mut count: usize = 0;
    let mut err_ptr: *mut c_char = ptr::null_mut();
    let rc = unsafe { ibis_ic_list_cameras(&mut ptr_devices, &mut count, &mut err_ptr) };
    if !err_ptr.is_null() {
        unsafe { ibis_ic_free_string(err_ptr) };
    }
    if rc != 0 || ptr_devices.is_null() || count == 0 {
        return Vec::new();
    }

    let normalized_exclude: Vec<String> = exclude_serials
        .iter()
        .map(|s| s.replace('-', "").to_ascii_lowercase())
        .collect();

    let slice = unsafe { std::slice::from_raw_parts(ptr_devices, count) };
    let mut devices = Vec::new();
    for dev in slice {
        let uuid = if dev.uuid.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(dev.uuid) }
                .to_string_lossy()
                .into_owned()
        };
        if uuid.is_empty() {
            continue;
        }
        let name = if dev.name.is_null() {
            "USB Camera".to_owned()
        } else {
            let s = unsafe { CStr::from_ptr(dev.name) }
                .to_string_lossy()
                .into_owned();
            if s.trim().is_empty() {
                "USB Camera".to_owned()
            } else {
                s
            }
        };
        let serial = if dev.serial.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(dev.serial) }
                .to_string_lossy()
                .into_owned()
        };
        let norm_serial = serial.replace('-', "").to_ascii_lowercase();
        let norm_uuid = uuid.replace('-', "").to_ascii_lowercase();
        if (!norm_serial.is_empty() && normalized_exclude.contains(&norm_serial))
            || normalized_exclude.contains(&norm_uuid)
        {
            continue;
        }
        // Unconditionally exclude Apple USB devices (0x05ac) and iOS device names from the
        // generic camera backend so an unlocked/custom-named iPhone can never bypass AFC + Photos.sqlite.
        let lower = name.to_ascii_lowercase();
        if dev.usb_vendor_id == 0x05ac
            || lower.contains("iphone")
            || lower.contains("ipad")
            || lower.contains("ipod")
        {
            continue;
        }
        devices.push(Device {
            locator: serde_json::json!({
                "backend": "image_capture",
                "serial": uuid,
                "phone": false,
            })
            .to_string(),
            name,
            kind: "Camera".into(),
            phone: false,
        });
    }
    unsafe { ibis_ic_free_devices(ptr_devices, count) };
    devices
}

struct ScanProgressCtx<'a> {
    emit: &'a dyn Fn(Message),
}

unsafe extern "C" fn scan_progress_trampoline(
    count: usize,
    folder: *const c_char,
    ctx: *mut c_void,
) {
    if ctx.is_null() {
        return;
    }
    let ctx = unsafe { &*(ctx as *const ScanProgressCtx<'_>) };
    let folder = if folder.is_null() {
        "Camera".to_owned()
    } else {
        unsafe { CStr::from_ptr(folder) }
            .to_string_lossy()
            .into_owned()
    };
    (ctx.emit)(Message::ScanProgress {
        count,
        folders: 1,
        folder,
    });
}

struct ListCtx<'a> {
    uuid: &'a str,
    emit: &'a dyn Fn(Message),
    batch: Vec<Item>,
    count: usize,
}

unsafe extern "C" fn media_item_trampoline(
    file_id: *const c_char,
    name: *const c_char,
    size: u64,
    modified_secs: u64,
    is_video: c_int,
    ctx: *mut c_void,
) {
    if ctx.is_null() || file_id.is_null() || name.is_null() {
        return;
    }
    let ctx = unsafe { &mut *(ctx as *mut ListCtx<'_>) };
    let file_id = unsafe { CStr::from_ptr(file_id) }.to_string_lossy();
    let name = unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned();
    let ext = Path::new(&name)
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    let video = is_video != 0 || is_video_ext(&ext);
    if !video && !is_photo_ext(&ext) {
        return;
    }
    let date = format_date_from_unix(modified_secs);
    ctx.batch.push(Item {
        metadata: Default::default(),
        visibility: Visibility::Normal,
        uri: make_uri(ctx.uuid, &file_id),
        name,
        video,
        size,
        modified: modified_secs,
        date,
    });
    ctx.count += 1;
    if ctx.batch.len() >= 100 {
        (ctx.emit)(Message::Items(std::mem::take(&mut ctx.batch)));
    }
}

pub fn list_media(uuid: &str, cancel: &AtomicBool, emit: &impl Fn(Message)) -> IoResult<usize> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Canceled".into());
    }
    emit(Message::Status("Opening camera session…".into()));
    let c_uuid = CString::new(uuid).map_err(|_| "Invalid camera identifier")?;
    let mut progress_ctx = ScanProgressCtx { emit };
    let mut list_ctx = ListCtx {
        uuid,
        emit,
        batch: Vec::new(),
        count: 0,
    };
    let mut err_ptr: *mut c_char = ptr::null_mut();
    let rc = unsafe {
        ibis_ic_list_media(
            c_uuid.as_ptr(),
            Some(cancel_trampoline),
            (cancel as *const AtomicBool) as *mut c_void,
            Some(scan_progress_trampoline),
            (&mut progress_ctx as *mut ScanProgressCtx<'_>) as *mut c_void,
            Some(media_item_trampoline),
            (&mut list_ctx as *mut ListCtx<'_>) as *mut c_void,
            &mut err_ptr,
        )
    };
    if rc != 0 {
        let msg = unsafe { take_error(err_ptr, "Could not list camera media") };
        return Err(msg.into());
    }
    if !err_ptr.is_null() {
        unsafe { ibis_ic_free_string(err_ptr) };
    }
    if !list_ctx.batch.is_empty() {
        emit(Message::Items(list_ctx.batch));
    }
    emit(Message::ScanProgress {
        count: list_ctx.count,
        folders: 1,
        folder: "Camera".into(),
    });
    emit(Message::Done);
    Ok(list_ctx.count)
}

pub fn thumbnail(item: &Item, cache_dir: &Path, cancel: &AtomicBool) -> IoResult<Option<PathBuf>> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Canceled".into());
    }
    let target = cache_dir.join(format!("{}.png", key(item)));
    if target.is_file() {
        return Ok(Some(target));
    }
    let Some((uuid, file_id)) = parse_uri(&item.uri) else {
        return Err("Invalid camera media URI".into());
    };
    let c_uuid = CString::new(uuid).map_err(|_| "Invalid camera identifier")?;
    let c_fid = CString::new(file_id).map_err(|_| "Invalid camera file identifier")?;
    let mut bytes_ptr: *mut u8 = ptr::null_mut();
    let mut len: usize = 0;
    let mut err_ptr: *mut c_char = ptr::null_mut();
    let rc = unsafe {
        ibis_ic_read_thumbnail(
            c_uuid.as_ptr(),
            c_fid.as_ptr(),
            Some(cancel_trampoline),
            (cancel as *const AtomicBool) as *mut c_void,
            &mut bytes_ptr,
            &mut len,
            &mut err_ptr,
        )
    };
    if rc != 0 {
        let msg = unsafe { take_error(err_ptr, "Could not read camera thumbnail") };
        return Err(msg.into());
    }
    if !err_ptr.is_null() {
        unsafe { ibis_ic_free_string(err_ptr) };
    }
    if bytes_ptr.is_null() || len == 0 {
        return Ok(None);
    }
    let bytes = unsafe { std::slice::from_raw_parts(bytes_ptr, len) }.to_vec();
    unsafe { ibis_ic_free_bytes(bytes_ptr) };
    save_preview_bytes(&bytes, &target, cancel)
}

struct CopyProgressCtx<'a> {
    cb: &'a mut dyn FnMut(u64, u64),
}

unsafe extern "C" fn copy_progress_trampoline(current: u64, total: u64, ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    let ctx = unsafe { &mut *(ctx as *mut CopyProgressCtx<'_>) };
    (ctx.cb)(current, total);
}

pub fn copy_item(
    item: &Item,
    dest: &Path,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<(), CopyError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(CopyError::Cancelled);
    }
    let Some((uuid, file_id)) = parse_uri(&item.uri) else {
        return Err(CopyError::Failed("Invalid camera media URI".into()));
    };
    let dest_str = dest
        .to_str()
        .ok_or_else(|| CopyError::Failed("Invalid destination path".into()))?;
    let c_uuid =
        CString::new(uuid).map_err(|_| CopyError::Failed("Invalid camera identifier".into()))?;
    let c_fid = CString::new(file_id)
        .map_err(|_| CopyError::Failed("Invalid camera file identifier".into()))?;
    let c_dest =
        CString::new(dest_str).map_err(|_| CopyError::Failed("Invalid destination path".into()))?;

    let mut progress_ctx = CopyProgressCtx { cb: on_progress };
    let mut err_ptr: *mut c_char = ptr::null_mut();
    let rc = unsafe {
        ibis_ic_copy_file(
            c_uuid.as_ptr(),
            c_fid.as_ptr(),
            c_dest.as_ptr(),
            Some(cancel_trampoline),
            (cancel as *const AtomicBool) as *mut c_void,
            Some(copy_progress_trampoline),
            (&mut progress_ctx as *mut CopyProgressCtx<'_>) as *mut c_void,
            &mut err_ptr,
        )
    };
    if rc == -2 || cancel.load(Ordering::Relaxed) {
        if !err_ptr.is_null() {
            unsafe { ibis_ic_free_string(err_ptr) };
        }
        return Err(CopyError::Cancelled);
    }
    if rc != 0 {
        let msg = unsafe { take_error(err_ptr, "Could not copy file from camera") };
        return Err(CopyError::Failed(msg));
    }
    if !err_ptr.is_null() {
        unsafe { ibis_ic_free_string(err_ptr) };
    }
    Ok(())
}

pub fn prepare_original(
    item: &Item,
    cache_dir: &Path,
    cancel: &AtomicBool,
    emit: &impl Fn(Message),
) -> IoResult<PathBuf> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Canceled".into());
    }
    let directory = cache_dir.join(key(item));
    fs::create_dir_all(&directory)?;
    let name = Path::new(&item.name)
        .file_name()
        .ok_or("Invalid filename")?;
    let target = directory.join(name);
    if fs::metadata(&target).is_ok_and(|meta| meta.is_file() && meta.len() == item.size) {
        emit(Message::Progress {
            current: item.size,
            total: item.size,
        });
        return Ok(target);
    }
    let partial = PartialFile::new(&target);
    let mut last_update = Instant::now();
    emit(Message::Progress {
        current: 0,
        total: item.size,
    });
    copy_item(item, &partial.0, cancel, &mut |current, total| {
        if last_update.elapsed() >= Duration::from_millis(100) || (total > 0 && current >= total) {
            last_update = Instant::now();
            emit(Message::Progress { current, total });
        }
    })
    .map_err(|e| match e {
        CopyError::Cancelled => "Canceled".to_string(),
        CopyError::Failed(msg) => msg,
    })?;
    if cancel.load(Ordering::Relaxed) {
        return Err("Canceled".into());
    }
    preserve_modified(&partial.0, item.modified);
    fs::rename(&partial.0, &target)?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ic_uri_round_trips_nested_file_ids() {
        let uri = make_uri("CAM-UUID-123", "42/100FUJI/DSCF 0001.RAF");
        assert_eq!(
            parse_uri(&uri),
            Some(("CAM-UUID-123", "42/100FUJI/DSCF 0001.RAF"))
        );
        assert_eq!(parse_uri("afc://udid/DCIM/a.jpg"), None);
        assert_eq!(parse_uri("ic://only-uuid"), None);
        assert_eq!(parse_uri("ic:///missing-uuid"), None);
    }
}
