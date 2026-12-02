# Windows Runtime and Installer

Windows release packages are self-contained. They bundle private copies of ExifTool (with portable Perl), FFmpeg, libmpv, the Vulkan loader, native image libraries, and libheif decoder plugins, so installation does not require internet access or changes to system `PATH`.

`Setup.exe` also embeds the Microsoft x64 Visual C++ Redistributable and installs it only when neither registry view reports a sufficiently recent version. Prerequisite failures and reboot requests are propagated to the user, and uninstalling ibis leaves the shared Microsoft runtime intact.

## Staging and building locally

From the repository root in an MSVC PowerShell session (after running `scripts/powershell/setup-deps.ps1`):

```powershell
cargo build --locked
./scripts/powershell/stage-windows-runtime.ps1 -BuildDir target/debug
./scripts/powershell/test-windows-runtime.ps1 -BuildDir target/debug
./scripts/powershell/build-installer.ps1 -BuildDir target/debug -OutputSuffix '-debug'
```

After staging, `target/debug/ibis.exe` can be launched directly. Always re-run `stage-windows-runtime.ps1` after rebuilding before generating another installer.

### How staging works

- Staging assembles a fresh payload in a temporary directory before refreshing the Ibis-owned subdirectories (`tools`, `plugins`, `licenses`, `prerequisites`) in the target build folder, so stale DLLs are never reused and unrelated Cargo outputs stay intact.
- External tool versions, URLs, and SHA-256 hashes are pinned in `scripts/powershell/windows-runtime-lock.json` and cached in `deps/downloads`. When bumping a tool, update its URL, version, and hash together and clear the old cached download.
- The embedded VC++ installer is checked for a valid Microsoft signature and must be at least as new as the build toolchain's redistributable DLLs.
- A recursive DLL import audit ensures only Windows API sets, supported VC++ runtime DLLs, and inbox DLLs listed in `scripts/powershell/windows-system-dlls.txt` remain external. Dynamically loaded plugins (such as libheif decoders) are staged explicitly and `runtime-manifest.json` marks the directory as a bundled install so ibis never silently falls back to system tools if a bundled file is missing.

Release CI runs the same staging and smoke-test scripts against a fresh `dist` directory. The portable ZIP includes the VC++ prerequisite installer for manual use; `Setup.exe` runs it automatically.

## Windows-specific runtime behavior

- **HEIF/AVIF plugins:** ibis loads bundled decoder plugins using Unicode Windows library paths and registers them with libheif once (avoiding `libheif-rs` 3.0's Windows path conversion issues and libheif's ANSI plugin loader). Encoder plugins are skipped, and at startup `LIBHEIF_PLUGIN_PATH` is set to `NUL` to block foreign or compiled-in vcpkg plugin paths. When ibis launches Explorer, the original environment variable is restored.
- **Unicode paths and ExifTool:** ExifTool arguments are passed over UTF-8 stdin (`-@ -`) so non-ASCII filenames are not mangled by Perl's Windows command-line decoding. Filenames that cannot be represented as UTF-8 argument lines are skipped with a warning so the rest of the folder still scans.
- **Canonical paths:** Paths are simplified with `dunce` where safe so scanner, folder picker, and watcher paths compare consistently, while keeping extended paths when required.

## Licensing notes

Bundled FFmpeg uses Gyan's GPL essentials build. Keep its `LICENSE` and `README`, along with the ExifTool/Perl and native-library notices, in distributed packages. Before publishing binaries, ensure any corresponding source or build materials required by those licenses are available.

## Validation

- **`test-windows-runtime.ps1`** launches the staged executable from an unrelated directory with only Windows system directories on `PATH`, checking scanning, metadata write/readback, and FFmpeg video decoding on disposable fixture copies (results stay in `target/runtime-smoke-*`).
- **Installer upgrade safety:** `Setup.exe` refuses to install into a nonempty folder unless the Windows uninstall registry confirms that exact directory is an existing ibis install, protecting arbitrary folders during both interactive and silent installs.

### Clean-VM release checklist

Development machines and CI runners already have system runtimes installed, so test `Setup.exe` on a clean Windows 10/11 x64 VM before shipping a release:

1. Start with no developer tools, ExifTool, FFmpeg, Vulkan loader, or VC++ runtime installed. Disconnect networking, run `Setup.exe`, and verify the prerequisite install and reboot flow.
2. Launch as a standard user. Scan and open JPEG, RAW, HEIC, and AVIF images, play a video, check its thumbnail, and edit a rating on a disposable photo.
3. Repeat on a machine with a newer VC++ runtime already present, then run an in-place upgrade.
4. Test installing to a custom path with spaces and non-ASCII characters.
5. Uninstall and confirm app files are removed while user settings, media, and the shared Microsoft VC++ runtime remain intact.
