#!/usr/bin/env bash
set -euo pipefail
if [[ ${1:-} == --help ]]; then echo 'Usage: install-macos.sh [OWNER/REPOSITORY] [vX.Y.Z|latest]'; exit 0; fi
REPO=${1:-${IBIS_REPO:-X0RA/Ibis}}
TAG=${2:-${IBIS_TAG:-latest}}
ASSET=ibis-macos-arm64.dmg
APP_NAME=ibis.app
APP_DEST=/Applications/ibis.app
[[ $(uname -s) == Darwin && $(uname -m) == arm64 ]] || { echo "Unsupported platform: this installer requires macOS Apple Silicon." >&2; exit 1; }
for tool in curl osascript shasum hdiutil ditto codesign; do
    command -v "$tool" >/dev/null || { echo "Required tool missing: $tool" >&2; exit 1; }
done
WORK_DIR=$(mktemp -d -t ibis-install.XXXXXX)
MOUNT_POINT=$WORK_DIR/mount
cleanup() { hdiutil detach "$MOUNT_POINT" -quiet >/dev/null 2>&1 || true; rm -rf "$WORK_DIR"; }
trap cleanup EXIT

fail() { printf '%s\n' "$*" >&2; exit 1; }
say() { printf '%s\n' "$*" || true; }
fetch() {
    local status
    local -a policy=(--max-time 60 --silent)
    if [[ $1 == *"/releases/download/"* ]]; then
        policy=(--speed-limit 1024 --speed-time 60)
        if [[ ${IBIS_ELEVATE:-} == gui ]]; then
            policy+=(--silent)
            say 'Downloading release asset…'
        else
            policy+=(--progress-bar)
        fi
    fi
    status=$(curl "${policy[@]}" --retry 2 --retry-delay 2 --retry-max-time 300 --show-error --location --proto '=https' --proto-redir '=https' --tlsv1.2 --connect-timeout 15 --max-filesize "$3" -w '%{http_code}' -o "$2" "$1") || fail 'Download failed or exceeded its size/time limit.'
    case "$status" in
        200) ;;
        403|429) fail 'GitHub rate limit reached, try again later.' ;;
        404) fail 'Release or pinned file not found.' ;;
        *) fail "Download failed with HTTP $status." ;;
    esac
    [[ $(wc -c < "$2") -le $3 ]] || fail 'Download exceeds size limit.'
}

parse_release() {
    osascript -l JavaScript - "$1" "$TAG" "$ASSET" <<'JXA'
ObjC.import("Foundation");
function run(argv) {
    const raw = $.NSString.stringWithContentsOfFileEncodingError(argv[0], $.NSUTF8StringEncoding, null);
    if (!raw || raw.isNil()) throw new Error("read failed");
    const data = JSON.parse(ObjC.unwrap(raw));
    const requested = argv[1], asset = argv[2];
    if (!data || typeof data !== "object" || Array.isArray(data)) throw new Error("invalid root");
    const tag = data.tag_name;
    if (typeof tag !== "string" || !/^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$/.test(tag)) throw new Error("invalid tag");
    if ((requested !== "latest" && requested !== tag) || data.draft !== false || data.prerelease !== false) throw new Error("invalid state");
    if (!Array.isArray(data.assets)) throw new Error("invalid assets");
    const matches = data.assets.filter(a => a && typeof a === "object" && a.name === asset);
    if (matches.length !== 1) throw new Error("asset match");
    const item = matches[0];
    if (item.state !== "uploaded" || typeof item.digest !== "string" || !/^sha256:[0-9a-f]{64}$/.test(item.digest)) throw new Error("invalid digest");
    if (!Number.isInteger(item.size) || item.size < 1 || item.size > 2147483648) throw new Error("invalid size");
    return [tag, item.digest.slice(7), String(item.size)].join("\n");
}
JXA
}

resolve() {
    [[ $REPO =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || fail 'Invalid repository.'
    [[ $TAG == latest || $TAG =~ ^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]] || fail 'Invalid release tag.'
    local endpoint="tags/$TAG"
    [[ $TAG != latest ]] || endpoint=latest
    fetch "https://api.github.com/repos/$REPO/releases/$endpoint" "$WORK_DIR/release.json" 2097152
    parse_release "$WORK_DIR/release.json" > "$WORK_DIR/resolved" || fail 'Release metadata is incomplete or invalid.'
    { read -r TAG; read -r DIGEST; read -r SIZE; } < "$WORK_DIR/resolved"
    fetch "https://github.com/$REPO/releases/download/$TAG/$ASSET" "$WORK_DIR/$ASSET" "$SIZE"
    say "Verifying release asset…"
    [[ $(wc -c < "$WORK_DIR/$ASSET") -eq $SIZE ]] || fail 'Asset size mismatch.'
    [[ $(shasum -a 256 "$WORK_DIR/$ASSET" | cut -d ' ' -f1) == "$DIGEST" ]] || fail 'Asset digest mismatch.'
}

resolve
mkdir "$MOUNT_POINT"
# Piped installs read this script from stdin, so tools must not consume it.
hdiutil attach "$WORK_DIR/$ASSET" -mountpoint "$MOUNT_POINT" -nobrowse -readonly -quiet < /dev/null || fail 'The downloaded disk image could not be opened.'
codesign --verify --deep --strict "$MOUNT_POINT/$APP_NAME" || fail 'The app signature could not be verified.'
[[ $("$MOUNT_POINT/$APP_NAME/Contents/MacOS/ibis" --version) == "ibis ${TAG#v}" ]] || fail 'Bundle version mismatch.'

# Quote one value for /bin/sh.
shell_quote() {
    printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"
}

# Copy the entire new bundle before moving the old one. Keep the backup until
# the final rename succeeds, including when the helper receives a signal.
replace_app() (
    set -euo pipefail
    trap '' PIPE
    if [[ ${IBIS_ELEVATE:-} == gui ]]; then trap '' HUP INT TERM; fi
    # This function runs in a subshell. Keep transaction state in that scope:
    # Bash 3.2 discards function locals before running its EXIT trap.
    source="$1" destination="$2" parent="" stage="" committed=0
    parent="$(dirname "$destination")"
    lock="$parent/.ibis-install-lock"
    mkdir "$lock" || { echo "Another install is active. If none is, remove $lock and try again." >&2; exit 1; }
    # Invoked indirectly by the EXIT trap below; ShellCheck misses this nested callback.
    # shellcheck disable=SC2317,SC2329
    cleanup_install() {
        local status=$?
        trap - EXIT
        if [[ ${IBIS_ELEVATE:-} == gui ]]; then trap '' HUP INT TERM; else trap - HUP INT TERM; fi
        if [[ -n "$stage" && -d "$stage/previous.app" && "$committed" == 0 ]]; then
            if ! { rm -rf "$destination" && mv "$stage/previous.app" "$destination"; }; then
                echo "Rollback failed. Move $stage/previous.app back to $destination, then remove $lock." >&2
                exit 1
            fi
        fi
        # A leftover backup is harmless, but a leftover lock blocks every later install.
        if [[ -n "$stage" ]]; then rm -rf "$stage" || echo "Warning: could not remove $stage" >&2; fi
        rmdir "$lock" || echo "Warning: could not remove $lock. Remove it before installing again." >&2
        exit "$status"
    }
    trap cleanup_install EXIT
    if [[ ${IBIS_ELEVATE:-} != gui ]]; then trap 'exit 1' HUP INT TERM; fi
    stage="$(mktemp -d "$parent/.ibis-update.XXXXXX")"
    ditto "$source" "$stage/new.app"
    [[ -x "$stage/new.app/Contents/MacOS/ibis" ]] || { echo 'The staged app is missing its executable.' >&2; exit 1; }
    codesign --verify --deep --strict "$stage/new.app" || { echo 'The staged app signature could not be verified.' >&2; exit 1; }
    [[ $("$stage/new.app/Contents/MacOS/ibis" --version) == "ibis $3" ]] || { echo "Staged app version mismatch." >&2; exit 1; }
    if [[ -e "$destination" ]]; then mv "$destination" "$stage/previous.app"; fi
    mv "$stage/new.app" "$destination"
    committed=1
)

# The same transaction runs with or without elevation. Pass paths as arguments.
REPLACE="/bin/bash -c $(shell_quote "set -euo pipefail; IBIS_ELEVATE=$(shell_quote "${IBIS_ELEVATE:-}"); $(declare -f replace_app); replace_app \"\$1\" \"\$2\" \"\$3\"") bash $(shell_quote "${MOUNT_POINT}/${APP_NAME}") $(shell_quote "$APP_DEST") $(shell_quote "${TAG#v}")"

# Until this point ibis's in-app updater may stop the installer, which is
# only downloading. It stops sending signals once it reads the "Installing to"
# line, so ignore them first: from here the app may be replaced.
if [ "${IBIS_ELEVATE:-}" = gui ]; then
    trap '' HUP INT TERM
fi
printf 'Installing to %s...\n' "$APP_DEST"
trap '' PIPE

if [ -w "/Applications" ] && { [ ! -e "$APP_DEST" ] || [ -w "$APP_DEST" ]; }; then
    /bin/sh -c "$REPLACE"
elif [ "${IBIS_ELEVATE:-}" = gui ]; then
    # ibis's in-app updater has no terminal for sudo, so use the standard
    # macOS administrator prompt. The command is passed as an argument, never
    # spliced into AppleScript source.
    say "Waiting for the macOS password dialog to write /Applications…"
    if ! OUTPUT="$(osascript \
        -e 'on run argv' \
        -e 'do shell script (item 1 of argv) with administrator privileges' \
        -e 'end run' \
        "$REPLACE" 2>&1)"; then
        case "$OUTPUT" in
            *-128*) say 'Permission was not granted.' >&2; exit 126 ;;
            *) say "$OUTPUT" >&2; exit 1 ;;
        esac
    fi
else
    say "Administrator access is needed to write /Applications; sudo will be used."
    sudo /bin/sh -c "$REPLACE"
fi

say 'Install external runtime tools with: brew install exiftool ffmpeg'
say 'The app is ad-hoc signed, not notarized. macOS may require approval in Privacy & Security.'

say "Installed. Open with: open \"${APP_DEST}\""
