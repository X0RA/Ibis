//! External ExifTool CLI adapter for batch metadata fallback, XMP rating writes,
//! and a bounded pool of persistent `-stay_open True` worker processes.
use serde_json::Value;
use std::{
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Stdio},
    sync::{
        Condvar, Mutex, OnceLock,
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    time::{Duration, Instant},
};

const MAX_STAY_OPEN_WORKERS: usize = 3;
const STAY_OPEN_CMD_TIMEOUT: Duration = Duration::from_secs(60);

struct StayOpenExifTool {
    child: Child,
    stdin: ChildStdin,
    stdout_rx: Receiver<Vec<u8>>,
    stderr_rx: Receiver<String>,
    next_id: u64,
    healthy: bool,
}

impl StayOpenExifTool {
    fn spawn() -> io::Result<Self> {
        let mut child = crate::runtime::tool("exiftool")
            .args([
                "-stay_open",
                "True",
                "-@",
                "-",
                "-common_args",
                "-charset",
                "filename=UTF8",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("Missing ExifTool stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("Missing ExifTool stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("Missing ExifTool stderr"))?;

        let (out_tx, out_rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("ibis-exiftool-stdout".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    match reader.read_until(b'\n', &mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if out_tx.send(line.clone()).is_err() {
                                break;
                            }
                        }
                    }
                }
            })
            .map_err(io::Error::other)?;

        let (err_tx, err_rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("ibis-exiftool-stderr".into())
            .spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if err_tx.send(line.clone()).is_err() {
                                break;
                            }
                        }
                    }
                }
            })
            .map_err(io::Error::other)?;

        Ok(Self {
            child,
            stdin,
            stdout_rx: out_rx,
            stderr_rx: err_rx,
            next_id: 1,
            healthy: true,
        })
    }

    fn execute(&mut self, args: &[String]) -> io::Result<(Vec<u8>, String)> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let ready_sentinel = format!("{{ready{id}}}");
        let err_sentinel = format!("{{ibis_err_{id}}}");

        let mut payload = Vec::with_capacity(args.len() * 24 + 64);
        // -echo4 must precede file paths and never follow `--` (which is disallowed in stay_open).
        payload.extend_from_slice(b"-echo4\n");
        payload.extend_from_slice(err_sentinel.as_bytes());
        payload.push(b'\n');
        for arg in args {
            payload.extend_from_slice(arg.as_bytes());
            payload.push(b'\n');
        }
        payload.extend_from_slice(format!("-execute{id}\n").as_bytes());
        self.stdin.write_all(&payload)?;
        self.stdin.flush()?;

        let deadline = Instant::now() + STAY_OPEN_CMD_TIMEOUT;
        let mut stdout_buf = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "ExifTool stay_open stdout timed out",
                ));
            }
            match self.stdout_rx.recv_timeout(remaining) {
                Ok(line) => {
                    if trim_crlf(&line) == ready_sentinel.as_bytes() {
                        break;
                    }
                    stdout_buf.extend_from_slice(&line);
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "ExifTool stay_open stdout timed out",
                    ));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "ExifTool stay_open stdout closed unexpectedly",
                    ));
                }
            }
        }

        let mut stderr_buf = String::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "ExifTool stay_open stderr timed out",
                ));
            }
            match self.stderr_rx.recv_timeout(remaining) {
                Ok(err_line) => {
                    if err_line.trim_end_matches(['\r', '\n']) == err_sentinel {
                        break;
                    }
                    stderr_buf.push_str(&err_line);
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "ExifTool stay_open stderr timed out",
                    ));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "ExifTool stay_open stderr closed unexpectedly",
                    ));
                }
            }
        }
        Ok((stdout_buf, stderr_buf))
    }
}

impl Drop for StayOpenExifTool {
    fn drop(&mut self) {
        if self.healthy {
            let _ = self.stdin.write_all(b"-stay_open\nFalse\n");
            let _ = self.stdin.flush();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn trim_crlf(line: &[u8]) -> &[u8] {
    let mut end = line.len();
    while end > 0 && (line[end - 1] == b'\n' || line[end - 1] == b'\r') {
        end -= 1;
    }
    &line[..end]
}

struct PoolState {
    idle: Vec<StayOpenExifTool>,
    active: usize,
    shutting_down: bool,
}

struct StayOpenPool {
    state: Mutex<PoolState>,
    available: Condvar,
}

impl StayOpenPool {
    fn new() -> Self {
        Self {
            state: Mutex::new(PoolState {
                idle: Vec::new(),
                active: 0,
                shutting_down: false,
            }),
            available: Condvar::new(),
        }
    }

    fn acquire(&self) -> io::Result<StayOpenExifTool> {
        let mut guard = self.state.lock().unwrap();
        loop {
            if guard.shutting_down {
                return Err(io::Error::other("ExifTool pool is shutting down"));
            }
            if let Some(worker) = guard.idle.pop() {
                guard.active += 1;
                return Ok(worker);
            }
            if guard.active < MAX_STAY_OPEN_WORKERS {
                guard.active += 1;
                drop(guard);
                match StayOpenExifTool::spawn() {
                    Ok(worker) => return Ok(worker),
                    Err(err) => {
                        let mut g = self.state.lock().unwrap();
                        g.active = g.active.saturating_sub(1);
                        self.available.notify_one();
                        return Err(err);
                    }
                }
            }
            guard = self.available.wait(guard).unwrap();
        }
    }

    fn release(&self, worker: Option<StayOpenExifTool>) {
        let mut guard = self.state.lock().unwrap();
        guard.active = guard.active.saturating_sub(1);
        let to_drop = if guard.shutting_down {
            worker
        } else {
            if let Some(w) = worker {
                guard.idle.push(w);
            }
            None
        };
        self.available.notify_one();
        drop(guard);
        drop(to_drop);
    }

    fn shutdown(&self) {
        let workers = {
            let mut guard = self.state.lock().unwrap();
            guard.shutting_down = true;
            self.available.notify_all();
            std::mem::take(&mut guard.idle)
        };
        drop(workers);
    }
}

fn stay_open_pool() -> &'static StayOpenPool {
    static POOL: OnceLock<StayOpenPool> = OnceLock::new();
    POOL.get_or_init(StayOpenPool::new)
}

/// Gracefully shuts down all idle persistent ExifTool processes (call on app exit
/// so no orphan `perl` processes survive after Ibis closes).
pub fn shutdown_stay_open() {
    stay_open_pool().shutdown();
}

/// Returns a UTF-8 path string safe to pass to `-stay_open` without `--`.
/// Paths containing newlines or starting with `-`, `@`, or `#` (ExifTool argfile
/// option/include/comment prefixes) return `None` so callers fall back to one-shot
/// ExifTool with `--`.
pub fn stay_open_safe_path(path: &Path) -> Option<String> {
    let s = path.to_str()?;
    if s.is_empty()
        || s.contains(['\r', '\n'])
        || s.starts_with(char::is_whitespace)
        || s.starts_with('-')
        || s.starts_with('@')
        || s.starts_with('#')
    {
        return None;
    }
    Some(s.to_owned())
}

fn run_stay_open_inner(args: &[String], retry_on_error: bool) -> io::Result<(Vec<u8>, String)> {
    if args.iter().any(|a| a.contains(['\r', '\n']) || a == "--") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ExifTool stay_open arguments cannot contain newlines or --",
        ));
    }
    let attempts = if retry_on_error { 2 } else { 1 };
    let pool = stay_open_pool();
    for attempt in 0..attempts {
        let mut worker = pool.acquire()?;
        match worker.execute(args) {
            Ok(out) => {
                pool.release(Some(worker));
                return Ok(out);
            }
            Err(err) => {
                // Mark unhealthy so Drop kills immediately without blocking on a wedged pipe.
                worker.healthy = false;
                drop(worker);
                pool.release(None);
                if attempt + 1 >= attempts {
                    return Err(err);
                }
            }
        }
    }
    unreachable!()
}

/// Execute a read-only ExifTool command on the persistent `-stay_open True` pool.
/// Retries once if an idle worker died before processing the request.
pub fn run_stay_open_read(args: &[String]) -> io::Result<(Vec<u8>, String)> {
    run_stay_open_inner(args, true)
}

/// Execute a mutating ExifTool write command on the persistent `-stay_open True` pool
/// without automatic retry (avoiding double-writes on ambiguity).
pub fn run_stay_open_write(args: &[String]) -> io::Result<(Vec<u8>, String)> {
    run_stay_open_inner(args, false)
}

const READ_BATCH_ARGS: &[&str] = &[
    "-json",
    "-G1",
    "-a",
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
];

pub fn read_batch(paths: &[PathBuf]) -> io::Result<(Vec<Value>, Vec<String>)> {
    let mut warnings = Vec::new();
    #[cfg(windows)]
    let paths: Vec<PathBuf> = paths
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
        .cloned()
        .collect();
    if paths.is_empty() {
        return Ok((Vec::new(), warnings));
    }

    let stay_open_paths: Option<Vec<String>> =
        paths.iter().map(|p| stay_open_safe_path(p)).collect();
    if let Some(safe_paths) = stay_open_paths {
        let mut args: Vec<String> =
            Vec::with_capacity(READ_BATCH_ARGS.len() + safe_paths.len() + 1);
        args.push("-q".to_owned());
        args.extend(READ_BATCH_ARGS.iter().map(|s| (*s).to_owned()));
        args.extend(safe_paths);
        if let Ok((stdout, stderr)) = run_stay_open_read(&args) {
            let message = stderr.trim();
            if !message.is_empty() {
                warnings.push(message.to_owned());
            }
            if stdout.trim_ascii().is_empty() && !message.is_empty() {
                return Ok((Vec::new(), warnings));
            }
            let records: Vec<Value> = serde_json::from_slice(&stdout)
                .map_err(|error| io::Error::other(format!("Invalid ExifTool response: {error}")))?;
            return Ok((records, warnings));
        }
    }

    let output = crate::runtime::exiftool_output(
        crate::runtime::tool("exiftool")
            .args(["-charset", "filename=UTF8"])
            .args(READ_BATCH_ARGS)
            .arg("--")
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
    if let Some(path_str) = stay_open_safe_path(&path) {
        let write_args = vec![
            "-overwrite_original".to_owned(),
            "-P".to_owned(),
            format!("-XMP-xmp:Rating={rating}"),
            path_str.clone(),
        ];
        if let Ok((stdout, stderr)) = run_stay_open_write(&write_args) {
            let stdout_text = String::from_utf8_lossy(&stdout);
            let stderr_text = stderr.trim();
            let updated_ok = stdout_text.contains("1 image files updated")
                || stdout_text.contains("1 image files unchanged");
            if stderr_text.contains("Error:")
                || stdout_text.contains("weren't updated due to errors")
                || !updated_ok
            {
                return Err(format!(
                    "Metadata was not saved: {}",
                    if stderr_text.is_empty() {
                        stdout_text.trim()
                    } else {
                        stderr_text
                    }
                ));
            }
            let verify_args = vec![
                "-json".to_owned(),
                "-n".to_owned(),
                "-XMP-xmp:Rating".to_owned(),
                path_str,
            ];
            let (verify_out, _) = run_stay_open_read(&verify_args)
                .map_err(|e| format!("Could not run ExifTool: {e}"))?;
            let records: Value = serde_json::from_slice(&verify_out).map_err(|e| e.to_string())?;
            if records[0]["Rating"].as_f64() != Some(rating as f64) {
                return Err("Could not verify the embedded rating after writing".into());
            }
            return Ok(());
        }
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
        for rating in [4, 4, -1, 0, 5] {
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
