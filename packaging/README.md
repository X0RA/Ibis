# Building, Dependencies, and Packaging

This document covers local builds, system dependencies, platform packaging, and how ibis releases and in-app updates work.

## Building from source

Local builds require stable Rust, a C++ compiler, `pkg-config`, LibRaw 0.22+, libjpeg-turbo, libjxl, libheif 1.17+ (with HEIC/AVIF decoders), libmpv, ExifTool, and FFmpeg (plus GLib/GIO and SQLite development files on Linux).

```sh
git clone https://github.com/X0RA/Ibis.git
cd Ibis
make dev       # build and run target/debug/ibis
make build     # build without launching
make check     # clippy / checks
make fmt       # rustfmt
cargo test
```

Common Makefile options:

- `make run ARGS="test_images"` passes arguments to `target/debug/ibis`.
- `make release` builds a release binary.
- `make install PREFIX="$HOME/.local"` installs the binary, desktop entry, and icon (add `PROFILE=release` for a release build, or `DESTDIR` for staging). `make uninstall` with the same `PREFIX` removes only the installed app files and leaves user settings, ratings, and cached thumbnails intact.
- For live UI inspection via Slint's MCP server: `SLINT_EMIT_DEBUG_INFO=1 SLINT_MCP_PORT=9315 make dev CARGO_FLAGS="--features slint/mcp"`.
- Standalone UI component previews with mock data live in `ui/previews/`.

Cargo's `dev` profile already optimizes the photo decoding crates while keeping debug symbols, so normal local testing does not need `--release`.

## Linux

Linux releases do not bundle shared libraries or external tools, except `libjxl` (and Highway), which are linked statically so prebuilt binaries do not depend on a distro-specific `libjxl` SONAME. Prebuilt binaries target Ubuntu 24.04 x86_64; other distributions may need a local source build if other shared library SONAMEs differ.

### Runtime dependencies

- LibRaw 0.22+ (releases link against 0.22.2)
- libheif 1.17+ with HEVC (`libde265`) and AV1 (`dav1d` or `libaom`) decoders
- libjpeg-turbo, libmpv, GLib/GIO, and SQLite
- `exiftool` on `PATH` (metadata fallback and optional XMP rating writes)
- `ffmpeg` on `PATH` (video thumbnails)
- An OpenGL-capable desktop and an XDG desktop portal backend (for folder selection)
- Optional: GVfs backends (`gvfs-gphoto2`, `gvfs-afc`, `usbmuxd`) for USB camera and iPhone import

**Arch Linux:**

```sh
sudo pacman -S libraw libheif libjpeg-turbo libjxl libde265 dav1d mpv ffmpeg perl-image-exiftool glib2 sqlite
# Optional, for USB camera / iPhone import:
sudo pacman -S gvfs gvfs-gphoto2 gvfs-afc libimobiledevice usbmuxd
# Additional packages for building from source:
sudo pacman -S base-devel pkgconf
```

**Ubuntu 24.04:**

```sh
# Runtime packages (enable Universe if needed):
sudo apt install libmpv2 libheif1 libturbojpeg libheif-plugin-libde265 \
  libheif-plugin-aomdec ffmpeg libimage-exiftool-perl libglib2.0-0t64 libsqlite3-0
# Optional, for USB camera / iPhone import:
sudo apt install gvfs gvfs-backends usbmuxd
# Additional packages for building from source:
sudo apt install build-essential clang cmake pkg-config curl ca-certificates \
  libfontconfig-dev libgl1-mesa-dev libwayland-dev libx11-dev libxcb-shape0-dev \
  libxcb-xfixes0-dev libxcursor-dev libxi-dev libxkbcommon-dev libxrandr-dev \
  libmpv-dev libheif-dev libturbojpeg0-dev libjpeg-dev libjxl-dev liblcms2-dev zlib1g-dev \
  libglib2.0-dev libsqlite3-dev
```

Ubuntu 24.04's stock LibRaw package is older than 0.22. Build LibRaw 0.22.2 from [source](https://www.libraw.org/download) — `scripts/setup-linux-ci.sh` contains the exact download, checksum verification, and build steps (note that running the whole script also installs Ubuntu development packages via `sudo`).

Before building, run `make check-deps`. To verify a built binary and runtime tools, run:

```sh
bash scripts/check-linux-deps.sh target/debug/ibis
```

### Release installer

```sh
bash scripts/install-linux.sh X0RA/Ibis "$HOME/.local"
# Pass a third argument (or set IBIS_TAG=vX.Y.Z) to pin a specific version.
```

The installer downloads the release binary, verifies its GitHub SHA-256 digest and size, fetches the launcher/icon/dependency files from that release's commit, checks system dependencies, and installs into `PREFIX`. It does not install system packages or modify file associations. When uninstalling manually, also remove `PREFIX/share/doc/ibis/linux-dependencies.md`.

## macOS (Apple Silicon)

Build dependencies:

```sh
xcode-select --install
brew install mpv libarchive libraw libheif jpeg-turbo jpeg-xl libimobiledevice pkg-config exiftool ffmpeg
export PKG_CONFIG_PATH="$(brew --prefix jpeg-turbo)/lib/pkgconfig:$(brew --prefix libarchive)/lib/pkgconfig:$(brew --prefix)/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
```

CI additionally uses `dylibbundler` to package an unsigned/ad-hoc-signed DMG containing `ibis.app` and its linked dylibs (including `libimobiledevice` for iPhone AFC import; USB cameras use macOS `ImageCaptureCore.framework`). `exiftool` and `ffmpeg` remain external Homebrew dependencies.

Homebrew compiles `libde265` and `libaom` directly into `libheif`, so the launcher points `LIBHEIF_PLUGIN_PATH` at an empty bundled directory to avoid conflicts with host plugins. The macOS installer script installs to `/Applications` (pass an optional `OWNER/REPOSITORY` or `IBIS_TAG`) and leaves macOS quarantine protection untouched; approve the app in **System Settings → Privacy & Security** if prompted.

## Windows (x64)

Source builds require Rust (MSVC), Visual Studio C++ Build Tools, 7-Zip, and a current [vcpkg](https://vcpkg.io) checkout. Set `VCPKG_ROOT` and run the dependency setup in the same PowerShell session used to build:

```powershell
scripts/powershell/setup-deps.ps1
cargo build --locked
```

This installs LibRaw 0.22+, libjpeg-turbo, libheif (with libde265 and dav1d), and libmpv. CI packages a self-contained ZIP and Inno Setup installer (`Setup.exe`) containing private copies of the native DLLs, HEIF plugins, ExifTool, FFmpeg, Vulkan loader, and Microsoft's VC++ runtime. See [packaging/windows.md](windows.md) for local staging commands, runtime details, and clean-VM validation steps.

> **Licensing note:** Before redistributing bundled native libraries or tools, check each component's license and any source-distribution requirements.

## Releases and in-app updates

### CI and release pipeline

- **CI** (`.github/workflows/ci.yml`) runs formatting, Clippy, debug tests, ShellCheck, desktop-entry validation, and the installer smoke tests (`scripts/test-installers.py`).
- **Releases** (`.github/workflows/release.yml`) run when a `vX.Y.Z` tag is pushed (or via manual `workflow_dispatch` with a version input). Each platform builds with `IBIS_RELEASE_VERSION`, packages its release artifact (using `scripts/package-macos.sh` on macOS and `scripts/powershell/` on Windows), and publishes a GitHub release once all three builds succeed.
- Published release assets include the Linux x86_64 binary, Apple Silicon DMG, Windows `Setup.exe`, and Windows ZIP. Unstamped local builds report a `-dev` suffix and never contact GitHub for updates.

### Installer guarantees

Both `install-linux.sh` and `install-macos.sh`:

- Parse GitHub release metadata with `python3` (or `jq` fallback) on Linux and macOS's built-in `osascript` JavaScript runtime on macOS, and verify the downloaded asset's SHA-256 digest and size before touching the destination.
- Hold an install lock, stage files alongside the destination, keep backups until replacement succeeds, and roll back on failure. Linux swaps the executable last; macOS verifies the ad-hoc signature and embedded version before replacing `/Applications/ibis.app`.
- Support `IBIS_ELEVATE=gui` for native password prompts when launched by the in-app updater (dismissing the prompt returns exit code `126`).

### In-app update checks

- Release builds check for a newer version 5 seconds after launch, at most once every 24 hours after a successful check. Manual checks in **Settings → Updates** bypass the throttle, and automatic checks can be turned off there.
- Copies installed via the Linux or macOS installer scripts can download and run a verified update directly from Settings. Updates apply on the next launch without restarting the app automatically.
- Windows installs and manual binary copies show a link to the GitHub release page instead.
