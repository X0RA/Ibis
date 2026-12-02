//! Release checks and explicitly requested installer transactions.
use super::{AppWindow, State};
use slint::ComponentHandle;
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
static NOTIFIED: AtomicBool = AtomicBool::new(false);
static CANCEL: AtomicBool = AtomicBool::new(false);
static COMMITTING: AtomicBool = AtomicBool::new(false);
static CLOSE: AtomicBool = AtomicBool::new(false);
static TASK: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
const RELEASES: &str = "https://github.com/X0RA/Ibis/releases/tag/";
fn version(s: &str) -> Option<(u64, u64, u64)> {
    let p: Vec<_> = s.split('.').collect();
    if p.len() != 3
        || p.iter().any(|s| {
            s.is_empty()
                || (s.len() > 1 && s.starts_with('0'))
                || !s.bytes().all(|b| b.is_ascii_digit())
        })
    {
        return None;
    }
    Some((p[0].parse().ok()?, p[1].parse().ok()?, p[2].parse().ok()?))
}
fn tag(s: &str) -> bool {
    s.strip_prefix('v').and_then(version).is_some()
}
pub(super) fn valid_url(s: &str) -> bool {
    s.strip_prefix(RELEASES).is_some_and(tag)
}
fn location(p: &Path) -> Option<PathBuf> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return (p == Path::new("/Applications/ibis.app/Contents/MacOS/ibis"))
            .then(|| PathBuf::from("/Applications"));
    }
    if !cfg!(all(target_os = "linux", target_arch = "x86_64"))
        || p.file_name()? != "ibis"
        || p.parent()?.file_name()? != "bin"
    {
        return None;
    }
    let prefix = p.parent()?.parent()?;
    if prefix == Path::new("/")
        || prefix == Path::new("/usr")
        || p.components()
            .any(|c| matches!(c.as_os_str().to_str(), Some("target" | ".cargo")))
        || !prefix.join("share/applications/ibis.desktop").is_file()
    {
        return None;
    }
    Some(prefix.to_owned())
}
#[derive(Clone)]
struct Release {
    tag: String,
    sha: Option<String>,
}
fn metadata(bytes: &[u8]) -> Result<Release, String> {
    let v: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let t = v["tag_name"]
        .as_str()
        .filter(|t| tag(t))
        .ok_or("Invalid release tag")?;
    if v["draft"] != false || v["prerelease"] != false {
        return Err("Not a stable release".into());
    }
    let asset = if cfg!(target_os = "macos") {
        "ibis-macos-arm64.dmg"
    } else {
        "ibis-linux-x86_64"
    };
    let assets: Vec<_> = v["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| a["name"] == asset)
        .collect();
    let hex = |s: &str, n| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
    let valid = assets.len() == 1
        && assets[0]["state"] == "uploaded"
        && assets[0]["size"]
            .as_u64()
            .is_some_and(|n| n > 0 && n <= 2 * 1024 * 1024 * 1024)
        && assets[0]["digest"]
            .as_str()
            .and_then(|s| s.strip_prefix("sha256:"))
            .is_some_and(|s| hex(s, 64));
    Ok(Release {
        tag: t.into(),
        sha: v["target_commitish"]
            .as_str()
            .filter(|s| valid && hex(s, 40))
            .map(str::to_owned),
    })
}
fn prepare(c: &mut Command) {
    c.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x08000000);
        crate::runtime::restore_external_environment(c);
    }
}
fn stop(child: &mut std::process::Child) {
    #[cfg(unix)]
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGTERM);
    }
    #[cfg(not(unix))]
    let _ = child.kill();
}
fn fetch(url: &str, limit: usize) -> Result<Vec<u8>, String> {
    let mut c = Command::new(if cfg!(target_os = "macos") {
        "/usr/bin/curl"
    } else {
        "curl"
    });
    c.args([
        "-q",
        "--silent",
        "--show-error",
        "--fail",
        "--location",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--tlsv1.2",
        "--connect-timeout",
        "10",
        "--max-time",
        "45",
        "--max-filesize",
        &limit.to_string(),
        "--user-agent",
        "ibis-updater",
        "--url",
        url,
    ]);
    fetch_command(c, limit)
}
fn fetch_command(mut c: Command, limit: usize) -> Result<Vec<u8>, String> {
    prepare(&mut c);
    let mut child = c.spawn().map_err(|e| e.to_string())?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let out = std::thread::spawn(move || {
        let mut b = Vec::new();
        let mut stdout = stdout;
        stdout.by_ref().take(limit as u64 + 1).read_to_end(&mut b)?;
        std::io::copy(&mut stdout, &mut std::io::sink())?;
        Ok::<_, std::io::Error>(b)
    });
    let err = std::thread::spawn(move || {
        let mut b = Vec::new();
        let mut stderr = stderr;
        stderr.by_ref().take(8192).read_to_end(&mut b)?;
        std::io::copy(&mut stderr, &mut std::io::sink())?;
        Ok::<_, std::io::Error>(b)
    });
    let started = Instant::now();
    let status = loop {
        if CANCEL.load(Ordering::SeqCst) || started.elapsed() > Duration::from_secs(50) {
            #[cfg(unix)]
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            #[cfg(not(unix))]
            let _ = child.kill();
        }
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            break s;
        }
        std::thread::sleep(Duration::from_millis(30));
    };
    let b = out.join().unwrap().map_err(|e| e.to_string())?;
    let e = err.join().unwrap().unwrap_or_default();
    if CANCEL.load(Ordering::SeqCst) {
        return Err("Update cancelled".into());
    }
    if !status.success() {
        let msg = String::from_utf8_lossy(&e);
        return Err(if msg.contains("403") || msg.contains("429") {
            "GitHub rate limit reached; try again later".into()
        } else {
            format!("Update download failed: {msg}")
        });
    }
    if b.len() > limit {
        return Err("Update response too large".into());
    }
    Ok(b)
}
fn installer(r: Release, prefix: PathBuf, weak: slint::Weak<AppWindow>) -> Result<(), String> {
    let script = if cfg!(target_os = "macos") {
        "install-macos.sh"
    } else {
        "install-linux.sh"
    };
    let b = fetch(
        &format!(
            "https://raw.githubusercontent.com/X0RA/Ibis/{}/scripts/{script}",
            r.sha.ok_or("Unpinned release")?
        ),
        256 * 1024,
    )?;
    if !b.starts_with(b"#!") {
        return Err("Invalid installer script".into());
    }
    let mut file = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
    file.write_all(&b).map_err(|e| e.to_string())?;
    let c = installer_command(file.path(), &r.tag, &prefix);
    run_installer(c, weak, Duration::from_secs(600))
}
fn installer_command(script: &Path, tag: &str, prefix: &Path) -> Command {
    let mut c = Command::new("/bin/bash");
    c.arg(script).arg("X0RA/Ibis");
    if cfg!(target_os = "linux") {
        c.arg(prefix);
    }
    c.arg(tag);
    scrub_installer(&mut c, std::env::vars_os().map(|(key, _)| key));
    c.env("IBIS_TAG", tag).env("IBIS_ELEVATE", "gui");
    if cfg!(target_os = "linux") {
        c.env("PREFIX", prefix);
    }
    c
}
fn scrub_installer(c: &mut Command, keys: impl Iterator<Item = std::ffi::OsString>) {
    for key in keys {
        if key.to_string_lossy().starts_with("BASH_FUNC_") {
            c.env_remove(key);
        }
    }
    for key in [
        "IBIS_REPO",
        "IBIS_TAG",
        "PREFIX",
        "BASH_ENV",
        "ENV",
        "SHELLOPTS",
        "BASHOPTS",
        "CDPATH",
        "GLOBIGNORE",
    ] {
        c.env_remove(key);
    }
}

fn run_installer(
    mut c: Command,
    weak: slint::Weak<AppWindow>,
    slow_after: Duration,
) -> Result<(), String> {
    prepare(&mut c);
    if CANCEL.load(Ordering::SeqCst) {
        return Err("Update cancelled".into());
    }
    let mut child = c.spawn().map_err(|e| e.to_string())?;
    let last = Arc::new(Mutex::new(String::new()));
    let pipes: Vec<Box<dyn Read + Send>> = vec![
        Box::new(child.stdout.take().unwrap()),
        Box::new(child.stderr.take().unwrap()),
    ];
    let readers: Vec<_> = pipes
        .into_iter()
        .map(|mut pipe| {
            let last = last.clone();
            std::thread::spawn(move || {
                let mut buf = [0; 1024];
                let mut line = Vec::new();
                loop {
                    let n = match pipe.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    for b in &buf[..n] {
                        if *b == b'\n' {
                            let text = String::from_utf8_lossy(&line);
                            if text.starts_with("Installing to ") {
                                COMMITTING.store(true, Ordering::SeqCst);
                            }
                            if !text.trim().is_empty() {
                                *last.lock().unwrap() = text.trim().to_owned();
                            }
                            line.clear();
                        } else if line.len() < 8192 {
                            line.push(*b);
                        }
                    }
                }
                if !line.is_empty() {
                    *last.lock().unwrap() = String::from_utf8_lossy(&line).trim().to_owned();
                }
            })
        })
        .collect();
    let started = Instant::now();
    let mut slow = false;
    let mut published = String::new();
    let status = loop {
        if CANCEL.load(Ordering::SeqCst) && !COMMITTING.load(Ordering::SeqCst) {
            stop(&mut child);
        }
        let progress = last.lock().unwrap().clone();
        let readable = progress
            .trim()
            .chars()
            .next()
            .is_some_and(char::is_alphabetic)
            && !progress.contains('%')
            && !progress.contains('\r');
        if readable && progress != published {
            published = progress.clone();
            let text: String = progress.chars().take(240).collect();
            let _ = weak.upgrade_in_event_loop(move |w| w.set_update_status(text.into()));
        }
        if !slow && started.elapsed() > slow_after {
            slow = true;
            let _ = weak.upgrade_in_event_loop(|w| {
                w.set_update_status(
                    "Installation is taking longer than expected; waiting safely…".into(),
                )
            });
        }
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
            break s;
        }
        std::thread::sleep(Duration::from_millis(30));
    };
    for reader in readers {
        let _ = reader.join();
    }
    if status.success() {
        Ok(())
    } else if status.code() == Some(126) {
        Err("Permission was declined; installation not changed".into())
    } else {
        let last = last.lock().unwrap();
        Err(if last.is_empty() {
            "The installer stopped without reporting a reason.".into()
        } else {
            format!("Installer failed: {last}")
        })
    }
}
fn release_state(remote: &str, installed: Option<&str>, running: Option<&str>) -> (bool, bool) {
    let baseline = installed
        .and_then(|t| t.strip_prefix('v').and_then(version))
        .or_else(|| running.and_then(version));
    (
        installed == Some(remote),
        baseline.is_some_and(|base| {
            remote
                .strip_prefix('v')
                .and_then(version)
                .is_some_and(|v| v > base)
        }),
    )
}
fn status_text(
    tag: &str,
    installed: bool,
    newer: bool,
    can_install: bool,
    pinned: bool,
    windows: bool,
) -> String {
    if installed {
        format!("Installed {tag}. It will be used next time you open ibis.")
    } else if !newer {
        format!("ibis is up to date (v{}).", crate::VERSION)
    } else if windows {
        format!("ibis {tag} is available. Download it from the release page.")
    } else if !can_install {
        format!("ibis {tag} is available. Update this copy the same way you installed it.")
    } else if !pinned {
        format!("Files for ibis {tag} aren't ready yet. Try again later.")
    } else {
        format!("ibis {tag} is available.")
    }
}
fn open_update_url(url: &str) -> Result<(), String> {
    if !valid_url(url) {
        return Err("Invalid release URL".into());
    }
    let mut command = Command::new(if cfg!(target_os = "windows") {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else {
        "xdg-open"
    });
    #[cfg(windows)]
    crate::runtime::restore_external_environment(&mut command);
    let mut child = command.arg(url).spawn().map_err(|e| e.to_string())?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn persist(state: &Mutex<State>) {
    if state.lock().unwrap().settings_load_error {
        return;
    }
    if let Err(e) = state
        .lock()
        .unwrap()
        .settings
        .save(&crate::paths::settings_path())
    {
        eprintln!("{e}");
    }
}
pub(super) fn wire(w: &AppWindow, state: Arc<Mutex<State>>) {
    let prefix = std::env::current_exe().ok().and_then(|p| location(&p));
    w.set_update_supported(prefix.is_some());
    w.set_update_development(crate::RELEASE_VERSION.and_then(version).is_none());
    w.set_auto_update_check(state.lock().unwrap().settings.auto_update_check);
    let release = Arc::new(Mutex::new(None::<Release>));
    let installed = Arc::new(Mutex::new(None::<String>));
    let weak = w.as_weak();
    let prefs = state.clone();
    w.on_change_auto_update_check(move |v| {
        if prefs.lock().unwrap().settings_load_error {
            if let Some(w) = weak.upgrade() {
                w.set_update_error(
                    "Settings could not be loaded; repair settings.json before saving preferences."
                        .into(),
                );
            }
            return;
        }
        prefs.lock().unwrap().settings.auto_update_check = v;
        persist(&prefs);
        if let Some(w) = weak.upgrade() {
            w.set_auto_update_check(v);
        }
    });
    let weak = w.as_weak();
    w.on_dismiss_update_notice(move || {
        if let Some(w) = weak.upgrade() {
            w.set_update_notice("".into());
        }
    });
    w.on_open_update_release(|url| {
        let _ = open_update_url(&url);
    });
    let weak = w.as_weak();
    let found = release.clone();
    let can_install = prefix.is_some();
    let prefs = state.clone();
    let checked_installed = installed.clone();
    w.on_check_app_update(move || {
        let Some(w) = weak.upgrade() else { return };
        if w.get_update_busy() || crate::RELEASE_VERSION.and_then(version).is_none() {
            return;
        }
        w.set_update_busy(true);
        w.set_update_error("".into());
        w.set_update_status("Checking for updates…".into());
        w.set_update_installable(false);
        w.set_update_latest("".into());
        w.set_update_url("".into());
        w.set_update_notice("".into());
        *found.lock().unwrap() = None;

        CANCEL.store(false, Ordering::SeqCst);
        let weak = weak.clone();
        let found = found.clone();
        let installed = checked_installed.clone();
        let prefs = prefs.clone();
        *TASK.lock().unwrap() = Some(std::thread::spawn(move || {
            let result = fetch(
                "https://api.github.com/repos/X0RA/Ibis/releases/latest",
                1024 * 1024,
            )
            .and_then(|b| metadata(&b));
            let _ = weak.upgrade_in_event_loop(move |w| {
                w.set_update_busy(false);
                match result {
                    Ok(r) => {
                        prefs.lock().unwrap().settings.last_update_check =
                            Some(chrono::Utc::now().timestamp());
                        persist(&prefs);
                        let installed = installed.lock().unwrap();
                        let (already_installed, newer) =
                            release_state(&r.tag, installed.as_deref(), crate::RELEASE_VERSION);
                        w.set_update_installed(already_installed);
                        w.set_update_latest(r.tag.clone().into());
                        w.set_update_url(format!("{RELEASES}{}", r.tag).into());
                        w.set_update_installable(newer && can_install && r.sha.is_some());
                        w.set_update_status(
                            status_text(
                                &r.tag,
                                already_installed,
                                newer,
                                can_install,
                                r.sha.is_some(),
                                cfg!(windows),
                            )
                            .into(),
                        );
                        if newer && !NOTIFIED.swap(true, Ordering::SeqCst) {
                            w.set_update_notice(
                                format!("ibis {} is available. Open Settings for updates.", r.tag)
                                    .into(),
                            );
                        }
                        *found.lock().unwrap() = Some(r);
                    }
                    Err(e) => {
                        w.set_update_status("Update check failed".into());
                        w.set_update_error(e.into());
                    }
                }
            });
        }));
    });
    let weak = w.as_weak();
    w.on_install_app_update(move || {
        let Some(w) = weak.upgrade() else { return };
        if w.get_update_busy() || !w.get_update_installable() {
            return;
        }
        let (Some(r), Some(p)) = (release.lock().unwrap().clone(), prefix.clone()) else {
            return;
        };
        w.set_update_busy(true);
        w.set_update_error("".into());
        w.set_update_status("Downloading the verified release installer…".into());
        CANCEL.store(false, Ordering::SeqCst);
        COMMITTING.store(false, Ordering::SeqCst);
        let weak = weak.clone();
        let installed = installed.clone();
        *TASK.lock().unwrap() = Some(std::thread::spawn(move || {
            let installed_tag = r.tag.clone();
            let result = installer(r, p, weak.clone());
            let _ = weak.upgrade_in_event_loop(move |w| {
                w.set_update_busy(false);
                match result {
                    Ok(()) => {
                        *installed.lock().unwrap() = Some(installed_tag.clone());
                        w.set_update_installed(true);
                        w.set_update_installable(false);
                        w.set_update_status(
                            status_text(&installed_tag, true, false, true, true, false).into(),
                        );
                    }
                    Err(e) => {
                        w.set_update_status("Installation did not complete".into());
                        w.set_update_error(e.into());
                    }
                }
                if CLOSE.load(Ordering::SeqCst) {
                    let _ = w.hide();
                }
            });
        }));
    });
    let weak = w.as_weak();
    w.window().on_close_requested(move || {
        CANCEL.store(true, Ordering::SeqCst);
        if COMMITTING.load(Ordering::SeqCst) && weak.upgrade().is_some_and(|w| w.get_update_busy())
        {
            CLOSE.store(true, Ordering::SeqCst);
            if let Some(w) = weak.upgrade() {
                w.set_update_status("Finishing the update…".into());
            }
            slint::CloseRequestResponse::KeepWindowShown
        } else {
            slint::CloseRequestResponse::HideWindow
        }
    });
    let weak = w.as_weak();
    slint::Timer::single_shot(Duration::from_secs(5), move || {
        if state.lock().unwrap().settings_load_error {
            return;
        }
        let s = state.lock().unwrap().settings.clone();
        if s.auto_update_check
            && s.last_update_check
                .is_none_or(|t| chrono::Utc::now().timestamp().saturating_sub(t) >= 86400)
            && let Some(w) = weak.upgrade()
        {
            w.invoke_check_app_update();
        }
    });
}
pub(super) fn shutdown() {
    CANCEL.store(true, Ordering::SeqCst);
    if let Some(t) = TASK.lock().unwrap().take() {
        let _ = t.join();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn helper_errors_streams_and_transaction_boundary() {
        let run = |script: &str| {
            let mut c = Command::new("/bin/bash");
            c.args(["-c", script]);
            run_installer(c, slint::Weak::default(), Duration::ZERO)
        };
        CANCEL.store(false, Ordering::SeqCst);
        COMMITTING.store(false, Ordering::SeqCst);
        assert!(
            run("echo denied >&2; exit 126")
                .unwrap_err()
                .contains("Permission")
        );
        assert!(
            run("printf '\\377bad error\\n' >&2; exit 1")
                .unwrap_err()
                .contains("bad error")
        );
        assert!(run("for ((i=0;i<5000;i++)); do echo stdout; echo stderr >&2; done").is_ok());
        let cancel = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(100));
            CANCEL.store(true, Ordering::SeqCst);
        });
        let start = Instant::now();
        assert!(run("sleep 30").is_err());
        cancel.join().unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
        CANCEL.store(false, Ordering::SeqCst);
        let cancel = std::thread::spawn(|| {
            while !COMMITTING.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            CANCEL.store(true, Ordering::SeqCst);
        });
        let start = Instant::now();
        assert!(run("echo 'Installing to fixture'; sleep 0.2; echo finished").is_ok());
        cancel.join().unwrap();
        assert!(start.elapsed() >= Duration::from_millis(200));
        CANCEL.store(false, Ordering::SeqCst);
        COMMITTING.store(false, Ordering::SeqCst);
        for (script, expected) in [
            ("printf abc", Ok(b"abc".to_vec())),
            ("printf abcdef", Err("Update response too large".into())),
        ] {
            let mut c = Command::new("/bin/bash");
            c.args(["-c", script]);
            assert_eq!(fetch_command(c, 3), expected);
        }
        let mut c = Command::new("/bin/bash");
        c.args(["-c", "printf '\\377download failed' >&2; exit 22"]);
        assert!(fetch_command(c, 3).unwrap_err().contains("download failed"));
        CANCEL.store(true, Ordering::SeqCst);
        let mut c = Command::new("/bin/bash");
        c.args(["-c", "sleep 30"]);
        assert_eq!(fetch_command(c, 3).unwrap_err(), "Update cancelled");
        CANCEL.store(false, Ordering::SeqCst);
    }
    #[test]
    fn installer_environment_is_scrubbed_without_global_mutation() {
        let command = installer_command(
            Path::new("/fixture/pinned.sh"),
            "v1.2.3",
            Path::new("/fixture/prefix"),
        );
        assert_eq!(command.get_program(), "/bin/bash");
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args[0], "/fixture/pinned.sh");
        assert_eq!(args[1], "X0RA/Ibis");
        assert_eq!(args.last().unwrap(), &std::ffi::OsStr::new("v1.2.3"));
        if cfg!(target_os = "linux") {
            assert_eq!(args[2], "/fixture/prefix");
        }
        let keys = [
            "BASH_ENV",
            "ENV",
            "SHELLOPTS",
            "BASHOPTS",
            "CDPATH",
            "GLOBIGNORE",
            "IBIS_REPO",
            "IBIS_TAG",
            "PREFIX",
            "BASH_FUNC_evil%%",
        ];
        let mut c = Command::new("/bin/bash");
        for key in keys {
            c.env(key, "hostile");
        }
        scrub_installer(&mut c, keys.into_iter().map(Into::into));
        for key in keys {
            assert!(c.get_envs().any(|(k, v)| k == key && v.is_none()));
        }
    }
    #[test]
    fn status_text_names_the_release_and_next_step() {
        let text = |installed, newer, can_install, pinned, windows| {
            status_text("v1.2.3", installed, newer, can_install, pinned, windows)
        };
        assert!(text(true, false, true, true, false).starts_with("Installed v1.2.3"));
        assert!(text(false, false, true, true, false).contains("up to date"));
        assert!(text(false, true, false, false, true).contains("release page"));
        assert!(text(false, true, false, true, false).contains("same way you installed"));
        assert!(text(false, true, true, false, false).contains("aren't ready"));
        assert_eq!(
            text(false, true, true, true, false),
            "ibis v1.2.3 is available."
        );
    }
    #[test]
    fn installed_release_is_not_reoffered() {
        assert_eq!(
            release_state("v1.2.3", Some("v1.2.3"), Some("1.0.0")),
            (true, false)
        );
        assert_eq!(
            release_state("v1.3.0", Some("v1.2.3"), Some("1.0.0")),
            (false, true)
        );
        assert_eq!(
            release_state("v1.1.0", Some("v1.2.3"), Some("1.0.0")),
            (false, false)
        );
    }
    #[test]
    fn versions_and_urls() {
        assert_eq!(
            release_state("v1.2.3", None, Some("garbage")),
            (false, false)
        );
        assert!(version("01.2.3").is_none());
        assert!(version("1.2.3-dev").is_none());
        assert!(version("1.10.0") > version("1.9.0"));
        assert!(valid_url(
            "https://github.com/X0RA/Ibis/releases/tag/v1.2.3"
        ));
        assert!(!valid_url(
            "https://github.com/X0RA/Ibis/releases/tag/v1.2.3/evil"
        ));
    }
    #[test]
    fn installer_location_requires_companion_desktop() {
        if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("bin/ibis");
        assert!(location(&exe).is_none());
        std::fs::create_dir_all(d.path().join("share/applications")).unwrap();
        std::fs::write(
            d.path().join("share/applications/ibis.desktop"),
            "[Desktop Entry]",
        )
        .unwrap();
        assert_eq!(location(&exe), Some(d.path().to_owned()));
        assert!(location(Path::new("/usr/bin/ibis")).is_none());
        assert!(location(&d.path().join("target/debug/ibis")).is_none());
    }
    #[test]
    fn installation_requires_unique_uploaded_asset_digest_size_and_commit() {
        let asset = if cfg!(target_os = "macos") {
            "ibis-macos-arm64.dmg"
        } else {
            "ibis-linux-x86_64"
        };
        let good = serde_json::json!({"tag_name":"v1.2.3","draft":false,"prerelease":false,"target_commitish":"a".repeat(40),"assets":[{"name":asset,"state":"uploaded","size":123,"digest":format!("sha256:{}","a".repeat(64))}]});
        let parse = |v: &serde_json::Value| metadata(&serde_json::to_vec(v).unwrap()).unwrap();
        assert!(parse(&good).sha.is_some());
        for (key, value) in [
            ("digest", serde_json::Value::Null),
            ("digest", "sha256:bad".into()),
            ("state", "new".into()),
            ("size", 0.into()),
            ("size", 2147483649u64.into()),
        ] {
            let mut v = good.clone();
            v["assets"][0][key] = value;
            assert!(parse(&v).sha.is_none());
        }
        let mut v = good.clone();
        v["target_commitish"] = "main".into();
        assert!(parse(&v).sha.is_none());
        let mut v = good.clone();
        v["assets"]
            .as_array_mut()
            .unwrap()
            .push(good["assets"][0].clone());
        assert!(parse(&v).sha.is_none());
    }
    #[test]
    fn metadata_gates() {
        let mut v = serde_json::json!({"tag_name":"v1.2.3","draft":false,"prerelease":false,"target_commitish":"a".repeat(40),"assets":[{"name":"ibis-linux-x86_64","state":"uploaded","size":123,"digest":format!("sha256:{}","a".repeat(64))}]});
        assert!(metadata(&serde_json::to_vec(&v).unwrap()).is_ok());
        v["tag_name"] = "v01.2.3".into();
        assert!(metadata(&serde_json::to_vec(&v).unwrap()).is_err());
    }
}
