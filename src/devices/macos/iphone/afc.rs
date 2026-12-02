//! Safe Rust wrapper around the C libimobiledevice AFC bridge (`src/native/macos_afc.c`).
use crate::devices::{Device, cache::IoResult, transfer::CopyError};
use std::{
    ffi::{CStr, CString, c_char, c_int},
    fs::File,
    io::Write,
    path::Path,
    ptr,
    sync::atomic::{AtomicBool, Ordering},
};

const READ_CHUNK: usize = 256 * 1024;

#[repr(C)]
struct IbisAfcDevice {
    udid: *mut c_char,
    name: *mut c_char,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct IbisAfcStat {
    pub(super) size: u64,
    pub(super) mtime_secs: u64,
    pub(super) mtime_ns: u64,
    pub(super) is_dir: c_int,
    pub(super) is_reg: c_int,
}

#[repr(C)]
struct IbisAfcSession {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn ibis_afc_free_string(s: *mut c_char);
    fn ibis_afc_free_devices(devices: *mut IbisAfcDevice, count: usize);
    fn ibis_afc_free_dir(entries: *mut *mut c_char, count: usize);

    fn ibis_afc_list_usb_devices(
        out_devices: *mut *mut IbisAfcDevice,
        out_count: *mut usize,
        out_err: *mut *mut c_char,
    ) -> c_int;

    fn ibis_afc_connect(udid: *const c_char, out_err: *mut *mut c_char) -> *mut IbisAfcSession;
    fn ibis_afc_disconnect(session: *mut IbisAfcSession);

    fn ibis_afc_read_dir(
        session: *mut IbisAfcSession,
        path: *const c_char,
        out_entries: *mut *mut *mut c_char,
        out_count: *mut usize,
        out_err: *mut *mut c_char,
    ) -> c_int;

    fn ibis_afc_stat(
        session: *mut IbisAfcSession,
        path: *const c_char,
        out_stat: *mut IbisAfcStat,
        out_err: *mut *mut c_char,
    ) -> c_int;

    fn ibis_afc_open_read(
        session: *mut IbisAfcSession,
        path: *const c_char,
        out_handle: *mut u64,
        out_err: *mut *mut c_char,
    ) -> c_int;

    fn ibis_afc_read(
        session: *mut IbisAfcSession,
        handle: u64,
        buf: *mut u8,
        len: u32,
        out_read: *mut u32,
        out_err: *mut *mut c_char,
    ) -> c_int;

    fn ibis_afc_close(session: *mut IbisAfcSession, handle: u64);
}

unsafe fn take_error(err_ptr: *mut c_char, fallback: &str) -> String {
    if err_ptr.is_null() {
        return fallback.to_owned();
    }
    let text = unsafe { CStr::from_ptr(err_ptr) }
        .to_string_lossy()
        .into_owned();
    unsafe { ibis_afc_free_string(err_ptr) };
    if text.is_empty() {
        fallback.to_owned()
    } else {
        text
    }
}

pub struct AfcSession {
    raw: *mut IbisAfcSession,
}

impl Drop for AfcSession {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { ibis_afc_disconnect(self.raw) };
            self.raw = ptr::null_mut();
        }
    }
}

struct AfcHandle<'a> {
    session: &'a AfcSession,
    handle: u64,
}

impl Drop for AfcHandle<'_> {
    fn drop(&mut self) {
        unsafe { ibis_afc_close(self.session.raw, self.handle) };
    }
}

pub(super) enum StatOutcome {
    Found(IbisAfcStat),
    NotFound,
}

impl AfcSession {
    pub fn connect(udid: &str) -> IoResult<Self> {
        let c_udid = CString::new(udid).map_err(|_| "Invalid iPhone identifier")?;
        let mut err_ptr: *mut c_char = ptr::null_mut();
        let raw = unsafe { ibis_afc_connect(c_udid.as_ptr(), &mut err_ptr) };
        if raw.is_null() {
            let msg = unsafe {
                take_error(
                    err_ptr,
                    "Unlock your iPhone and tap Trust This Computer, then try again.",
                )
            };
            return Err(msg.into());
        }
        if !err_ptr.is_null() {
            unsafe { ibis_afc_free_string(err_ptr) };
        }
        Ok(Self { raw })
    }

    pub(super) fn read_dir(&self, path: &str) -> IoResult<Vec<String>> {
        let c_path = CString::new(path).map_err(|_| "Invalid AFC directory path")?;
        let mut entries_ptr: *mut *mut c_char = ptr::null_mut();
        let mut count: usize = 0;
        let mut err_ptr: *mut c_char = ptr::null_mut();
        let rc = unsafe {
            ibis_afc_read_dir(
                self.raw,
                c_path.as_ptr(),
                &mut entries_ptr,
                &mut count,
                &mut err_ptr,
            )
        };
        if rc != 0 {
            let msg = unsafe { take_error(err_ptr, "Could not read iPhone directory") };
            return Err(msg.into());
        }
        if !err_ptr.is_null() {
            unsafe { ibis_afc_free_string(err_ptr) };
        }
        if entries_ptr.is_null() || count == 0 {
            return Ok(Vec::new());
        }
        let slice = unsafe { std::slice::from_raw_parts(entries_ptr, count) };
        let mut out = Vec::with_capacity(count);
        for &ptr in slice {
            if !ptr.is_null() {
                out.push(
                    unsafe { CStr::from_ptr(ptr) }
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
        unsafe { ibis_afc_free_dir(entries_ptr, count) };
        Ok(out)
    }

    pub(super) fn stat(&self, path: &str) -> IoResult<StatOutcome> {
        let c_path = CString::new(path).map_err(|_| "Invalid AFC file path")?;
        let mut st = IbisAfcStat::default();
        let mut err_ptr: *mut c_char = ptr::null_mut();
        let rc = unsafe { ibis_afc_stat(self.raw, c_path.as_ptr(), &mut st, &mut err_ptr) };
        if rc == -2 {
            if !err_ptr.is_null() {
                unsafe { ibis_afc_free_string(err_ptr) };
            }
            return Ok(StatOutcome::NotFound);
        }
        if rc != 0 {
            let msg = unsafe { take_error(err_ptr, "Could not inspect iPhone file") };
            return Err(msg.into());
        }
        if !err_ptr.is_null() {
            unsafe { ibis_afc_free_string(err_ptr) };
        }
        Ok(StatOutcome::Found(st))
    }

    fn open_read(&self, path: &str) -> IoResult<AfcHandle<'_>> {
        let c_path = CString::new(path).map_err(|_| "Invalid AFC file path")?;
        let mut handle: u64 = 0;
        let mut err_ptr: *mut c_char = ptr::null_mut();
        let rc =
            unsafe { ibis_afc_open_read(self.raw, c_path.as_ptr(), &mut handle, &mut err_ptr) };
        if rc != 0 {
            let msg = unsafe { take_error(err_ptr, "Could not open iPhone file") };
            return Err(msg.into());
        }
        if !err_ptr.is_null() {
            unsafe { ibis_afc_free_string(err_ptr) };
        }
        Ok(AfcHandle {
            session: self,
            handle,
        })
    }

    fn read_chunk(&self, handle: &AfcHandle<'_>, buf: &mut [u8]) -> IoResult<usize> {
        let mut bytes_read: u32 = 0;
        let mut err_ptr: *mut c_char = ptr::null_mut();
        let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let rc = unsafe {
            ibis_afc_read(
                self.raw,
                handle.handle,
                buf.as_mut_ptr(),
                len,
                &mut bytes_read,
                &mut err_ptr,
            )
        };
        if rc != 0 {
            let msg = unsafe { take_error(err_ptr, "Could not read iPhone file") };
            return Err(msg.into());
        }
        if !err_ptr.is_null() {
            unsafe { ibis_afc_free_string(err_ptr) };
        }
        Ok(bytes_read as usize)
    }

    pub(super) fn read_all_bounded(
        &self,
        path: &str,
        max_bytes: usize,
        cancel: &AtomicBool,
    ) -> IoResult<Vec<u8>> {
        if cancel.load(Ordering::Relaxed) {
            return Err("Canceled".into());
        }
        let handle = self.open_read(path)?;
        let mut out = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("Canceled".into());
            }
            let n = self.read_chunk(&handle, &mut buf)?;
            if n == 0 {
                break;
            }
            if out.len() + n > max_bytes {
                return Err("Device preview is too large".into());
            }
            out.extend_from_slice(&buf[..n]);
        }
        Ok(out)
    }

    pub fn copy_to_file(
        &self,
        afc_path: &str,
        dest: &Path,
        expected_size: u64,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(u64, u64),
    ) -> Result<(), CopyError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(CopyError::Cancelled);
        }
        let handle = self
            .open_read(afc_path)
            .map_err(|e| CopyError::Failed(e.to_string()))?;
        let mut out = File::create(dest).map_err(|e| CopyError::Failed(e.to_string()))?;
        let mut buf = vec![0u8; READ_CHUNK];
        let mut copied = 0u64;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(CopyError::Cancelled);
            }
            let n = self
                .read_chunk(&handle, &mut buf)
                .map_err(|e| CopyError::Failed(e.to_string()))?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])
                .map_err(|e| CopyError::Failed(e.to_string()))?;
            copied += n as u64;
            on_progress(copied, expected_size.max(copied));
        }
        out.flush().map_err(|e| CopyError::Failed(e.to_string()))?;
        if copied != expected_size {
            return Err(CopyError::Failed(format!(
                "Incomplete transfer from iPhone ({copied} of {expected_size} bytes)"
            )));
        }
        Ok(())
    }
}

pub fn discover() -> (Vec<Device>, Vec<String>) {
    let mut ptr_devices: *mut IbisAfcDevice = ptr::null_mut();
    let mut count: usize = 0;
    let mut err_ptr: *mut c_char = ptr::null_mut();
    let rc = unsafe { ibis_afc_list_usb_devices(&mut ptr_devices, &mut count, &mut err_ptr) };
    if !err_ptr.is_null() {
        unsafe { ibis_afc_free_string(err_ptr) };
    }
    if rc != 0 || ptr_devices.is_null() || count == 0 {
        return (Vec::new(), Vec::new());
    }

    let slice = unsafe { std::slice::from_raw_parts(ptr_devices, count) };
    let mut devices = Vec::with_capacity(count);
    let mut udids = Vec::with_capacity(count);
    for dev in slice {
        let udid = if dev.udid.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(dev.udid) }
                .to_string_lossy()
                .into_owned()
        };
        if udid.is_empty() {
            continue;
        }
        let name = if dev.name.is_null() {
            "iPhone / iPad".to_owned()
        } else {
            let s = unsafe { CStr::from_ptr(dev.name) }
                .to_string_lossy()
                .into_owned();
            if s.trim().is_empty() {
                "iPhone / iPad".to_owned()
            } else {
                s
            }
        };
        udids.push(udid.clone());
        devices.push(Device {
            locator: serde_json::json!({
                "backend": "afc",
                "serial": udid,
                "phone": true,
            })
            .to_string(),
            name,
            kind: "Phone / tablet".into(),
            phone: true,
        });
    }
    unsafe { ibis_afc_free_devices(ptr_devices, count) };
    (devices, udids)
}
