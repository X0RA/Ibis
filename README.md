<p align="center">
  <img src="ui/assets/appicon.png" alt="ibis icon" width="128">
</p>

# ibis

A fast, folder-based photo and video browser built with Rust and [Slint](https://slint.dev). Point it at any folder to browse, cull, deduplicate, and organize your media without importing everything into a locked-in catalog.

## What it does

- **Browse & view:** Grid and list views grouped by day, month, or year, with a zoomable photo viewer, full-resolution RAW development on demand, and built-in video playback via mpv.
- **Broad format support:** JPEG, PNG, WebP, TIFF, HEIC, AVIF, JPEG XL, video files, and camera RAW formats (CR2, CR3, NEF, ARW, RAF, DNG, and more).
- **Cull & rate:** Star ratings, rejection flags, RAW + JPEG pairing, a metadata inspector, slideshows, and trash with undo. Ratings are stored locally by default, with optional XMP writing in Settings.
- **Filter & search:** Narrow down large folders by media type, search text, rating, dimensions (exact, under, or over per axis), camera, lens, file format, file size, orientation, or GPS — plus right-click pivots to match a photo's dimensions, camera, or format.
- **Organize & deduplicate:** Select Mode (`⌘A` / `Ctrl+A` or `Shift+Click`) for batch Move/Copy into structured subfolders (by date, camera, media type, format, rating, or resolution) with confirmed undo, plus an on-demand exact duplicate scanner with smart copy-name selection.
- **Device import (Linux & macOS):** Pull photos and videos straight from USB cameras, iPhones, or external drives into organized folders.
- **Live folder watching:** Automatically picks up added, moved, or deleted files (with a pause toggle for big copies) and includes an in-app keybinds reference (`?`).

## Installation

Grab the latest release from [GitHub Releases](https://github.com/X0RA/Ibis/releases), or use the installer scripts below.

### macOS (Apple Silicon)

The app bundle includes its linked image and video libraries. Install the two external tools with Homebrew first:

```sh
brew install exiftool ffmpeg
```

Then install ibis into `/Applications`:

```sh
curl -fsSL https://raw.githubusercontent.com/X0RA/Ibis/main/scripts/install-macos.sh | bash
```

Because the app is not notarized, macOS may ask you to approve it under **System Settings → Privacy & Security** on first launch.

### Windows (x64)

Download `Setup.exe` or the portable ZIP from [GitHub Releases](https://github.com/X0RA/Ibis/releases).

Everything needed to run ibis — including ExifTool, FFmpeg, libmpv, and image decoder plugins — is bundled. The installer also installs the Microsoft Visual C++ x64 runtime automatically if your machine doesn't already have it. If you use the ZIP, keep all bundled folders and DLLs alongside `ibis.exe`.

### Linux (x86_64)

Linux releases are dynamically linked against system libraries (built on Ubuntu 24.04) and require ExifTool and FFmpeg on `PATH`, an OpenGL desktop, and an XDG desktop portal for folder selection.

**Arch Linux:**

```sh
sudo pacman -S libraw libheif libjpeg-turbo libde265 dav1d mpv ffmpeg perl-image-exiftool glib2 sqlite
# Optional, for USB camera and iPhone import:
sudo pacman -S gvfs gvfs-gphoto2 gvfs-afc libimobiledevice usbmuxd
```

**Ubuntu 24.04:**

```sh
sudo apt install libmpv2 libheif1 libturbojpeg libheif-plugin-libde265 \
  libheif-plugin-aomdec ffmpeg libimage-exiftool-perl libglib2.0-0t64 libsqlite3-0
# Optional, for USB camera and iPhone import:
sudo apt install gvfs gvfs-backends usbmuxd
```

> **Note for Ubuntu 24.04:** Stock Ubuntu 24.04 ships an older LibRaw than the `0.22+` version ibis requires. You'll need LibRaw 0.22.2+ installed (see [packaging/README.md](packaging/README.md)).

Then install ibis:

```sh
curl -fsSL https://raw.githubusercontent.com/X0RA/Ibis/main/scripts/install-linux.sh | PREFIX="$HOME/.local" bash
```

Make sure `~/.local/bin` is on your `PATH`.

---

Looking for source builds, packaging scripts, or release details? See [packaging/README.md](packaging/README.md).
