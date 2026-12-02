#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 3 ]]; then
    echo "Usage: package-macos.sh <binary> <version> <output-dmg>" >&2
    exit 2
fi

BIN_PATH=$1
VERSION=$2
OUT_DMG=$3
APP_NAME=ibis
APP_BUNDLE_ID=io.github.ibis

WORK_DIR=$(mktemp -d -t ibis-package.XXXXXX)
trap 'rm -rf "$WORK_DIR"' EXIT

APP_DIR="$WORK_DIR/stage/${APP_NAME}.app"
ICONSET="$WORK_DIR/ibis.iconset"
mkdir -p \
    "${APP_DIR}/Contents/MacOS" \
    "${APP_DIR}/Contents/Resources/heif-plugins" \
    "${APP_DIR}/Contents/Frameworks" \
    "${ICONSET}"

# Build .icns from the 1024px app icon
APPICON="ui/assets/appicon-1024.png"
for size in 16 32 128 256 512; do
    sips -z "$size" "$size" "$APPICON" --out "${ICONSET}/icon_${size}x${size}.png" >/dev/null
    sips -z $((size * 2)) $((size * 2)) "$APPICON" --out "${ICONSET}/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "${ICONSET}" -o "${APP_DIR}/Contents/Resources/${APP_NAME}.icns"

# Assemble app bundle
cp "$BIN_PATH" "${APP_DIR}/Contents/MacOS/${APP_NAME}"
chmod +x "${APP_DIR}/Contents/MacOS/${APP_NAME}"
cat > "${APP_DIR}/Contents/MacOS/launch" <<'LAUNCH'
#!/bin/sh
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
export PATH="${PATH}:/opt/homebrew/bin:/usr/local/bin"
# Homebrew compiles libde265 and libaom directly into libheif.1.dylib.
# Point LIBHEIF_PLUGIN_PATH at an empty bundled directory so mismatched
# host Homebrew plugins are never loaded at runtime.
export LIBHEIF_PLUGIN_PATH="${SCRIPT_DIR}/../Resources/heif-plugins"
exec "${SCRIPT_DIR}/ibis" "$@"
LAUNCH
chmod +x "${APP_DIR}/Contents/MacOS/launch"
cp packaging/README.md "${APP_DIR}/Contents/Resources/Dependencies.md"
echo 'Install external tools with: brew install exiftool ffmpeg' > "$WORK_DIR/stage/README.txt"

# Bundle dynamic libraries
dylibbundler \
    --overwrite-files \
    --bundle-deps \
    --fix-file "${APP_DIR}/Contents/MacOS/${APP_NAME}" \
    --dest-dir "${APP_DIR}/Contents/Frameworks/" \
    --install-path "@executable_path/../Frameworks/"

# dylibbundler can rewrite multiple LC_RPATHs to the same path, which modern
# macOS dyld rejects with Abort trap: 6. Deduplicate them before signing.
python3 - "${APP_DIR}/Contents/MacOS/${APP_NAME}" "${APP_DIR}/Contents/Frameworks" <<'PY'
import collections, os, pathlib, stat, subprocess, sys
targets = [pathlib.Path(sys.argv[1])]
targets.extend(p for p in sorted(pathlib.Path(sys.argv[2]).glob("*.dylib")) if not p.is_symlink())
for path in targets:
    lines = subprocess.check_output(["otool", "-l", str(path)], text=True).splitlines()
    rpaths = [
        lines[i + 2].strip().removeprefix("path ").rsplit(" (offset ", 1)[0]
        for i, line in enumerate(lines)
        if line.strip() == "cmd LC_RPATH" and i + 2 < len(lines) and lines[i + 2].strip().startswith("path ")
    ]
    dups = {r: c for r, c in collections.Counter(rpaths).items() if c > 1}
    if dups:
        os.chmod(path, path.stat().st_mode | stat.S_IWUSR)
        for rpath, count in dups.items():
            for _ in range(count - 1):
                subprocess.run(["install_name_tool", "-delete_rpath", rpath, str(path)], check=True)
PY

cat > "${APP_DIR}/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleDisplayName</key>
  <string>${APP_NAME}</string>
  <key>CFBundleExecutable</key>
  <string>launch</string>
  <key>CFBundleIdentifier</key>
  <string>${APP_BUNDLE_ID}</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>${APP_NAME}</string>
  <key>CFBundleIconFile</key>
  <string>${APP_NAME}</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundleVersion</key>
  <string>${VERSION}</string>
  <key>LSMinimumSystemVersion</key>
  <string>14.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSPrincipalClass</key>
  <string>NSApplication</string>
</dict>
</plist>
EOF

plutil -lint "${APP_DIR}/Contents/Info.plist"

# Audit that neither the executable nor any bundled dylib depends on Homebrew/local paths.
bad_refs=0
while IFS= read -r -d '' bin; do
    while IFS= read -r dep; do
        dep="${dep#"${dep%%[![:space:]]*}"}"
        dep="${dep%% (*}"
        case "$dep" in
            ""|/System/Library/*|/usr/lib/*|@rpath/*|@loader_path/*|@executable_path/*) ;;
            *)
                echo "Unbundled dependency in ${bin}: ${dep}" >&2
                bad_refs=1
                ;;
        esac
    done < <(otool -L "$bin" | tail -n +2)
done < <(
    printf '%s\0' "${APP_DIR}/Contents/MacOS/${APP_NAME}"
    find "${APP_DIR}/Contents/Frameworks" -type f -name '*.dylib' -print0
)
[[ $bad_refs -eq 0 ]]

codesign --force --deep --sign - "${APP_DIR}"
codesign --verify --deep --strict --verbose=2 "${APP_DIR}"
[[ $("${APP_DIR}/Contents/MacOS/launch" --version) == "ibis ${VERSION}" ]]

mkdir -p "$(dirname "$OUT_DMG")"
hdiutil create \
    -volname "${APP_NAME}" \
    -srcfolder "$WORK_DIR/stage" \
    -ov \
    -format UDZO \
    "$OUT_DMG"
