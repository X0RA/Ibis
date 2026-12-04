use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    time::SystemTime,
};

pub(super) fn path_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

pub(super) fn is_same_location(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if !path_exists(b) {
        return false;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Computes the next available unique filename in `dir`, e.g. `IMG_0001-1.JPG`.
pub fn unique_target_path(dir: &Path, file_name: &str) -> PathBuf {
    crate::fileops::unique_target_path(dir, file_name, crate::fileops::SuffixStyle::Dash)
}

pub(super) fn split_stem_ext(file_name: &str) -> (&str, Option<&str>) {
    crate::fileops::split_stem_ext(file_name)
}

pub(super) fn format_suffixed_name(stem: &str, ext: Option<&str>, n: u64) -> String {
    crate::fileops::format_suffixed_name(stem, ext, n, crate::fileops::SuffixStyle::Dash)
}

/// Finds a single shared `-N` suffix so all members of a RAW+JPEG pair remain paired in `dir`.
pub(super) fn unique_group_target_paths(dir: &Path, file_names: &[String]) -> Vec<PathBuf> {
    if file_names.len() <= 1 {
        return file_names
            .iter()
            .map(|name| unique_target_path(dir, name))
            .collect();
    }
    for n in 1u64.. {
        let candidates: Vec<PathBuf> = file_names
            .iter()
            .map(|name| {
                let (stem, ext) = split_stem_ext(name);
                dir.join(format_suffixed_name(stem, ext, n))
            })
            .collect();
        if candidates.iter().all(|c| !path_exists(c)) {
            return candidates;
        }
    }
    unreachable!()
}

#[cfg(unix)]
pub(super) fn file_identity(meta: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
pub(super) fn file_identity(_meta: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

pub(super) fn file_sha256(path: &Path) -> io::Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

#[cfg(target_os = "macos")]
pub(super) fn copy_macos_xattrs(src: &Path, dst: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_src = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL in source path"))?;
    let c_dst = CString::new(dst.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "interior NUL in destination path",
        )
    })?;

    let list_len = unsafe {
        libc::listxattr(
            c_src.as_ptr(),
            std::ptr::null_mut(),
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
    if list_len < 0 {
        let err = io::Error::last_os_error();
        if matches!(
            err.raw_os_error(),
            Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::EPERM)
        ) {
            return Ok(());
        }
        return Err(err);
    }
    if list_len == 0 {
        return Ok(());
    }
    let mut name_buf = vec![0u8; list_len as usize];
    let got_len = unsafe {
        libc::listxattr(
            c_src.as_ptr(),
            name_buf.as_mut_ptr() as *mut libc::c_char,
            name_buf.len(),
            libc::XATTR_NOFOLLOW,
        )
    };
    if got_len < 0 {
        return Err(io::Error::last_os_error());
    }
    name_buf.truncate(got_len as usize);

    for raw_name in name_buf.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let c_name = CString::new(raw_name).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid extended attribute name",
            )
        })?;
        let val_len = unsafe {
            libc::getxattr(
                c_src.as_ptr(),
                c_name.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        if val_len < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut val_buf = vec![0u8; val_len as usize];
        if val_len > 0 {
            let read_len = unsafe {
                libc::getxattr(
                    c_src.as_ptr(),
                    c_name.as_ptr(),
                    val_buf.as_mut_ptr() as *mut libc::c_void,
                    val_buf.len(),
                    0,
                    libc::XATTR_NOFOLLOW,
                )
            };
            if read_len < 0 {
                return Err(io::Error::last_os_error());
            }
            val_buf.truncate(read_len as usize);
        }
        let rc = unsafe {
            libc::setxattr(
                c_dst.as_ptr(),
                c_name.as_ptr(),
                val_buf.as_ptr() as *const libc::c_void,
                val_buf.len(),
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub(super) fn copy_macos_xattrs(_src: &Path, _dst: &Path) -> io::Result<()> {
    Ok(())
}

pub(super) enum TransferOutcome {
    Done { sha256: Option<[u8; 32]> },
    AlreadyExists,
}

#[cfg(target_os = "macos")]
pub(crate) fn rename_exclusive_same_fs(src: &Path, dst: &Path) -> io::Result<Option<bool>> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_src = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL in source path"))?;
    let c_dst = CString::new(dst.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "interior NUL in destination path",
        )
    })?;
    let rc = unsafe { libc::renamex_np(c_src.as_ptr(), c_dst.as_ptr(), libc::RENAME_EXCL) };
    if rc == 0 {
        return Ok(Some(true));
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::AlreadyExists || err.raw_os_error() == Some(libc::EEXIST) {
        return Ok(Some(false));
    }
    if matches!(
        err.raw_os_error(),
        Some(libc::EXDEV | libc::ENOTSUP | libc::EOPNOTSUPP | libc::EINVAL)
    ) {
        return Ok(None);
    }
    Err(err)
}

#[cfg(target_os = "linux")]
pub(crate) fn rename_exclusive_same_fs(src: &Path, dst: &Path) -> io::Result<Option<bool>> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_src = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL in source path"))?;
    let c_dst = CString::new(dst.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "interior NUL in destination path",
        )
    })?;
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            c_src.as_ptr(),
            libc::AT_FDCWD,
            c_dst.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        return Ok(Some(true));
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::AlreadyExists || err.raw_os_error() == Some(libc::EEXIST) {
        return Ok(Some(false));
    }
    if matches!(
        err.raw_os_error(),
        Some(libc::EXDEV | libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
    ) {
        return Ok(None);
    }
    Err(err)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn rename_exclusive_same_fs(_src: &Path, _dst: &Path) -> io::Result<Option<bool>> {
    Ok(None)
}

pub(super) struct CopiedFileInfo {
    sha256: [u8; 32],
    src_size: u64,
    src_modified: Option<SystemTime>,
    src_identity: Option<(u64, u64)>,
}

pub(super) fn copy_file_no_clobber_inner(
    src: &Path,
    dst: &Path,
    strict_metadata: bool,
) -> io::Result<Option<CopiedFileInfo>> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};

    let mut output = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };

    let mut input = match fs::File::open(src) {
        Ok(file) => file,
        Err(err) => {
            drop(output);
            let _ = fs::remove_file(dst);
            return Err(err);
        }
    };

    let src_meta = match input.metadata() {
        Ok(meta) => meta,
        Err(err) => {
            drop(output);
            let _ = fs::remove_file(dst);
            return Err(err);
        }
    };
    let src_size = src_meta.len();
    let src_modified = src_meta.modified().ok();
    let src_identity = file_identity(&src_meta);

    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let copy_res = (|| -> io::Result<()> {
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            output.write_all(&buf[..n])?;
        }
        Ok(())
    })();
    if let Err(err) = copy_res {
        drop(output);
        let _ = fs::remove_file(dst);
        return Err(err);
    }

    let perms_res = output.set_permissions(src_meta.permissions());
    let mut times = fs::FileTimes::new();
    if let Some(modified) = src_modified {
        times = times.set_modified(modified);
    }
    if let Ok(accessed) = src_meta.accessed() {
        times = times.set_accessed(accessed);
    }
    let times_res = output.set_times(times);
    drop(output);
    let xattr_res = copy_macos_xattrs(src, dst);

    if strict_metadata && let Err(err) = perms_res.and(times_res).and(xattr_res) {
        let _ = fs::remove_file(dst);
        return Err(err);
    }
    // For destructive cross-volume moves (strict_metadata == true), flush destination bytes,
    // applied metadata/xattrs, and parent directory entry to storage before unlinking source.
    if strict_metadata {
        let file_sync = fs::File::open(dst).and_then(|f| f.sync_all());
        if let Err(err) = file_sync {
            let _ = fs::remove_file(dst);
            return Err(err);
        }
        #[cfg(unix)]
        if let Some(parent) = dst.parent() {
            let dir_sync = fs::File::open(parent).and_then(|dir| dir.sync_all());
            if let Err(err) = dir_sync
                && !matches!(
                    err.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
                )
                && !matches!(
                    err.raw_os_error(),
                    Some(libc::EINVAL | libc::EBADF | libc::EOPNOTSUPP)
                )
            {
                let _ = fs::remove_file(dst);
                return Err(err);
            }
        }
    }

    let sha256: [u8; 32] = hasher.finalize().into();
    Ok(Some(CopiedFileInfo {
        sha256,
        src_size,
        src_modified,
        src_identity,
    }))
}

pub(super) fn copy_file_no_clobber(src: &Path, dst: &Path) -> io::Result<TransferOutcome> {
    match copy_file_no_clobber_inner(src, dst, false)? {
        None => Ok(TransferOutcome::AlreadyExists),
        Some(info) => Ok(TransferOutcome::Done {
            sha256: Some(info.sha256),
        }),
    }
}

pub(super) fn source_still_matches(src: &Path, info: &CopiedFileInfo) -> bool {
    let Ok(current) = fs::symlink_metadata(src) else {
        return false;
    };
    if current.is_symlink() || current.len() != info.src_size {
        return false;
    }
    if let Some(expected_id) = info.src_identity
        && file_identity(&current) != Some(expected_id)
    {
        return false;
    }
    if let Some(expected_mtime) = info.src_modified
        && current.modified().ok() != Some(expected_mtime)
    {
        return false;
    }
    true
}

pub(super) fn move_file_cross_volume_no_clobber(
    src: &Path,
    dst: &Path,
) -> io::Result<TransferOutcome> {
    let Some(info) = copy_file_no_clobber_inner(src, dst, true)? else {
        return Ok(TransferOutcome::AlreadyExists);
    };
    if !source_still_matches(src, &info) {
        let _ = fs::remove_file(dst);
        return Err(io::Error::other(
            "Source file changed while moving; kept newer source file",
        ));
    }
    fs::remove_file(src)?;
    Ok(TransferOutcome::Done {
        sha256: Some(info.sha256),
    })
}

pub(super) fn move_file_no_clobber(src: &Path, dst: &Path) -> io::Result<TransferOutcome> {
    if let Some(moved) = rename_exclusive_same_fs(src, dst)? {
        if !moved {
            return Ok(TransferOutcome::AlreadyExists);
        }
        return Ok(TransferOutcome::Done { sha256: None });
    }
    move_file_cross_volume_no_clobber(src, dst)
}

pub(super) fn ensure_dir_tracked(
    dir: &Path,
    created_dirs: &mut Vec<PathBuf>,
    created_set: &mut HashSet<PathBuf>,
) -> io::Result<()> {
    if dir.exists() {
        return Ok(());
    }
    let mut missing = Vec::new();
    let mut current = dir;
    while !current.exists() {
        missing.push(current.to_path_buf());
        match current.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => current = parent,
            _ => break,
        }
    }
    missing.reverse();
    for ancestor in missing {
        match fs::create_dir(&ancestor) {
            Ok(()) => {
                if created_set.insert(ancestor.clone()) {
                    created_dirs.push(ancestor);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}
