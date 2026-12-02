//! External tools remain system-provided on Unix; Windows packages carry their own.
use std::process::Command;

#[cfg(windows)]
static ORIGINAL_HEIF_PLUGIN_PATH: std::sync::OnceLock<Option<std::ffi::OsString>> =
    std::sync::OnceLock::new();

/// Called at the start of main, before worker threads or libheif initialization.
#[cfg(windows)]
pub fn initialize() -> std::io::Result<()> {
    if directory().join("plugins/libheif").is_dir()
        || directory().join("runtime-manifest.json").is_file()
    {
        ORIGINAL_HEIF_PLUGIN_PATH.get_or_init(|| std::env::var_os("LIBHEIF_PLUGIN_PATH"));
        unsafe extern "C" {
            fn _putenv_s(name: *const std::ffi::c_char, value: *const std::ffi::c_char) -> i32;
        }
        // An unset/empty value would restore libheif's compiled-in vcpkg path.
        // NUL is a reserved Windows device, never a directory containing DLLs.
        // Use the CRT setter because libheif reads getenv(), not the Win32 API.
        // SAFETY: main calls this before starting any threads or using libheif.
        let result = unsafe { _putenv_s(c"LIBHEIF_PLUGIN_PATH".as_ptr(), c"NUL".as_ptr()) };
        if result != 0 {
            return Err(std::io::Error::from_raw_os_error(result));
        }
    }
    Ok(())
}

/// Keep Ibis's private plugin configuration out of external desktop programs.
#[cfg(windows)]
pub fn restore_external_environment(command: &mut Command) {
    if let Some(original) = ORIGINAL_HEIF_PLUGIN_PATH.get() {
        match original {
            Some(value) => {
                command.env("LIBHEIF_PLUGIN_PATH", value);
            }
            None => {
                command.env_remove("LIBHEIF_PLUGIN_PATH");
            }
        }
    }
}

/// Windows Perl's command-line decoding can lose Unicode filenames. ExifTool
/// recommends UTF-8 argument-file input instead. Unix keeps its original argv.
pub fn exiftool_output(command: &mut Command) -> std::io::Result<std::process::Output> {
    #[cfg(not(windows))]
    {
        command.output()
    }
    #[cfg(windows)]
    {
        use std::io::Write;
        use std::process::Stdio;
        let mut input = Vec::new();
        for arg in command.get_args() {
            let arg = arg
                .to_str()
                .filter(|arg| !arg.contains(['\r', '\n']))
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "ExifTool argument is not a valid UTF-8 line",
                    )
                })?;
            input.extend_from_slice(arg.as_bytes());
            input.push(b'\n');
        }
        let mut child = tool("exiftool")
            .args(["-charset", "filename=UTF8", "-@", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let written = child.stdin.take().unwrap().write_all(&input);
        let output = child.wait_with_output()?;
        if output.status.success() {
            written?;
        }
        Ok(output)
    }
}

pub fn tool(name: &str) -> Command {
    #[cfg(not(windows))]
    let command = Command::new(name);
    #[cfg(windows)]
    let command = {
        use std::os::windows::process::CommandExt;
        let root = directory();
        let bundled = root.join("tools").join(name).join(format!("{name}.exe"));
        // A damaged installation must not silently run a different system tool.
        let mut command = if bundled.is_file() || root.join("runtime-manifest.json").is_file() {
            Command::new(bundled)
        } else {
            Command::new(name)
        };
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        command
    };
    command
}

#[cfg(windows)]
pub fn directory() -> std::path::PathBuf {
    let exe = std::env::current_exe().expect("Cannot locate the Ibis executable");
    let root = exe.parent().expect("Executable has no parent");
    // Cargo unit-test binaries live one level below the staged debug runtime.
    #[cfg(test)]
    if root.file_name().is_some_and(|name| name == "deps") {
        return root.parent().unwrap().to_path_buf();
    }
    root.to_path_buf()
}

#[cfg(windows)]
pub fn heif() -> Result<&'static libheif_rs::LibHeif, String> {
    struct Runtime {
        lib: libheif_rs::LibHeif,
        _plugins: Vec<libloading::Library>,
    }
    static HEIF: std::sync::OnceLock<Result<Runtime, String>> = std::sync::OnceLock::new();
    HEIF.get_or_init(|| {
        let root = directory();
        let plugins = root.join("plugins/libheif");
        let mut libraries = Vec::new();
        if plugins.is_dir() || root.join("runtime-manifest.json").is_file() {
            for entry in std::fs::read_dir(&plugins).map_err(|e| e.to_string())? {
                let path = entry.map_err(|e| e.to_string())?.path();
                if path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"))
                {
                    // libheif-rs 3.0 converts Windows paths to an empty CString;
                    // libheif's own loader uses ANSI LoadLibraryA. libloading uses
                    // LoadLibraryExW, so private plugins also work in Unicode paths.
                    // SAFETY: these are native plugins shipped with this runtime.
                    libraries.push(
                        unsafe { libloading::Library::new(&path) }
                            .map_err(|e| format!("Cannot load {}: {e}", path.display()))?,
                    );
                }
            }
            if libraries.is_empty() {
                return Err(format!(
                    "No bundled HEIF plugins found in {}",
                    plugins.display()
                ));
            }
        }
        // Declare the guard after the libraries so it is dropped first on error.
        let lib = libheif_rs::LibHeif::new();
        let mut decoders = 0;
        for library in &libraries {
            // SAFETY: plugin_info is the documented libheif plugin ABI. The
            // owning libraries and initialization guard remain alive together.
            unsafe {
                let info = library
                    .get::<*const libheif_sys::heif_plugin_info>(b"plugin_info\0")
                    .map_err(|e| e.to_string())?;
                let info = &**info;
                if info.version != 1 || info.plugin.is_null() {
                    return Err("Unsupported bundled HEIF decoder plugin".into());
                }
                if info.type_ == libheif_sys::heif_plugin_type_heif_plugin_type_encoder {
                    continue;
                }
                if info.type_ != libheif_sys::heif_plugin_type_heif_plugin_type_decoder {
                    return Err("Unknown bundled HEIF plugin type".into());
                }
                let error = libheif_sys::heif_register_decoder_plugin(info.plugin.cast());
                if error.code != 0 {
                    return Err(format!(
                        "Could not register HEIF decoder ({} / {})",
                        error.code, error.subcode
                    ));
                }
                decoders += 1;
            }
        }
        if !libraries.is_empty() && decoders == 0 {
            return Err("The bundled HEIF plugins contain no decoder".into());
        }
        Ok(Runtime {
            lib,
            _plugins: libraries,
        })
    })
    .as_ref()
    .map(|runtime| &runtime.lib)
    .map_err(Clone::clone)
}
