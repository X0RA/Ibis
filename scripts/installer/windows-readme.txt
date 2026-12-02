ibis for Windows (x64)
======================

Run ibis.exe directly, or pass a photo, video, or folder path on the command line.
Requires Windows 10/11 (64-bit) and an OpenGL-capable graphics driver.

Installer (Setup.exe)
---------------------
Includes everything ibis needs: ExifTool, FFmpeg, libmpv, the Vulkan loader,
image libraries, HEIF/AVIF plugins, and the Microsoft Visual C++ x64 runtime.
Installation works offline, requires administrator permission, and does not
modify your system PATH. If the installer asks for a restart, reboot before
launching ibis.

Portable ZIP
------------
Extract the entire archive, keeping the DLLs, tools, and plugins folders next
to ibis.exe. If ibis fails to start due to a missing Microsoft Visual C++
runtime, run prerequisites\vc_redist.x64.exe once first.

Settings, uninstalling, and licenses
------------------------------------
- Settings and ratings are stored in %APPDATA%\ibis.
- Uninstalling removes only the application files; your settings, photos,
  videos, and the shared Microsoft Visual C++ runtime are left untouched.
- Third-party licenses and notices are in the licenses folder (including
  FFmpeg notices in licenses\ffmpeg and the mpv build source link in
  licenses\mpv). ExifTool files and notices are in tools\exiftool.
