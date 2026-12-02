#!/usr/bin/env bash
set -euo pipefail
if [[ ${1:-} == --help ]]; then echo 'Usage: install-linux.sh [OWNER/REPOSITORY] [PREFIX] [vX.Y.Z|latest]'; exit 0; fi
REPO=${1:-${IBIS_REPO:-X0RA/Ibis}}
PREFIX=${2:-${PREFIX:-/usr/local}}
TAG=${3:-${IBIS_TAG:-latest}}
[[ $PREFIX == /* ]] || { echo 'Prefix must be absolute.' >&2; exit 2; }
[[ $(uname -s) == Linux && $(uname -m) == x86_64 ]] || { echo "Unsupported platform: this installer requires Linux x86_64." >&2; exit 1; }
for tool in curl sha256sum install; do
    command -v "$tool" >/dev/null || { echo "Required tool missing: $tool" >&2; exit 1; }
done
if ! command -v python3 >/dev/null && ! command -v jq >/dev/null; then
    echo 'Required tool missing: python3 or jq' >&2
    exit 1
fi
WORK_DIR=$(mktemp -d -t ibis-install.XXXXXX)
trap 'rm -rf "$WORK_DIR"' EXIT
ASSET=ibis-linux-x86_64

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
    if command -v python3 >/dev/null; then
        python3 - "$1" "$TAG" "$ASSET" <<'PY'
import json, re, sys
with open(sys.argv[1], encoding="utf-8") as f:
    data = json.load(f)
requested, asset = sys.argv[2], sys.argv[3]
tag = data.get("tag_name") if isinstance(data, dict) else None
if not isinstance(tag, str) or not re.fullmatch(r"v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)", tag):
    sys.exit(1)
if (requested != "latest" and requested != tag) or data.get("draft") is not False or data.get("prerelease") is not False:
    sys.exit(1)
source = data.get("target_commitish")
if not isinstance(source, str):
    sys.exit(1)
if not re.fullmatch(r"[0-9a-fA-F]{40}", source):
    source = tag
assets = data.get("assets")
if not isinstance(assets, list):
    sys.exit(1)
matches = [a for a in assets if isinstance(a, dict) and a.get("name") == asset]
if len(matches) != 1:
    sys.exit(1)
item = matches[0]
digest, size = item.get("digest"), item.get("size")
if item.get("state") != "uploaded" or not isinstance(digest, str) or not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
    sys.exit(1)
if type(size) is not int or not (1 <= size <= 2147483648):
    sys.exit(1)
print(tag, source, digest[7:], size, sep="\n")
PY
    else
        jq -er --arg requested "$TAG" --arg asset "$ASSET" '
            select(
                type == "object"
                and (.tag_name | type == "string" and test("^v(0|[1-9][0-9]*)\\.(0|[1-9][0-9]*)\\.(0|[1-9][0-9]*)$"))
                and ($requested == "latest" or .tag_name == $requested)
                and .draft == false and .prerelease == false
                and (.target_commitish | type == "string")
                and (.assets | type == "array")
            )
            | ([.assets[] | select(type == "object" and .name == $asset)] | select(length == 1) | .[0]) as $a
            | select(
                $a.state == "uploaded"
                and ($a.digest | type == "string" and test("^sha256:[0-9a-f]{64}$"))
                and ($a.size | type == "number" and floor == . and . >= 1 and . <= 2147483648)
            )
            | .tag_name,
              (if (.target_commitish | test("^[0-9a-fA-F]{40}$")) then .target_commitish else .tag_name end),
              ($a.digest | sub("^sha256:"; "")),
              ($a.size | tostring)
        ' "$1"
    fi
}

resolve() {
    [[ $REPO =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || fail 'Invalid repository.'
    [[ $TAG == latest || $TAG =~ ^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]] || fail 'Invalid release tag.'
    local endpoint="tags/$TAG"
    [[ $TAG != latest ]] || endpoint=latest
    fetch "https://api.github.com/repos/$REPO/releases/$endpoint" "$WORK_DIR/release.json" 2097152
    parse_release "$WORK_DIR/release.json" > "$WORK_DIR/resolved" || fail 'Release metadata is incomplete or invalid.'
    { read -r TAG; read -r SOURCE_REF; read -r DIGEST; read -r SIZE; } < "$WORK_DIR/resolved"
    fetch "https://github.com/$REPO/releases/download/$TAG/$ASSET" "$WORK_DIR/$ASSET" "$SIZE"
    say "Verifying release asset…"
    [[ $(wc -c < "$WORK_DIR/$ASSET") -eq $SIZE ]] || fail 'Asset size mismatch.'
    [[ $(sha256sum "$WORK_DIR/$ASSET" | cut -d ' ' -f1) == "$DIGEST" ]] || fail 'Asset digest mismatch.'
}

resolve
for pair in 'packaging/ibis.desktop ibis.desktop' 'ui/assets/appicon.png ibis.png' 'scripts/check-linux-deps.sh check-linux-deps.sh' 'packaging/README.md linux-dependencies.md'; do
    read -r path file <<< "$pair"
    fetch "https://raw.githubusercontent.com/$REPO/$SOURCE_REF/$path" "$WORK_DIR/$file" 1048576
done
[[ $(head -n 1 "$WORK_DIR/ibis.desktop") == '[Desktop Entry]' ]] || fail 'Invalid desktop file.'
grep -q '^Exec=ibis\( \|$\)' "$WORK_DIR/ibis.desktop" || fail 'Invalid desktop command.'
[[ $(od -An -tx1 -N8 "$WORK_DIR/ibis.png" | tr -d ' \n') == 89504e470d0a1a0a ]] || fail 'Invalid icon.'
[[ $(head -c 2 "$WORK_DIR/check-linux-deps.sh") == '#!' ]] || fail 'Invalid dependency checker.'
if command -v desktop-file-validate >/dev/null; then desktop-file-validate "$WORK_DIR/ibis.desktop"; fi
chmod +x "$WORK_DIR/$ASSET"
bash "$WORK_DIR/check-linux-deps.sh" "$WORK_DIR/$ASSET" || fail "Missing dependencies; see https://github.com/$REPO/blob/$SOURCE_REF/packaging/README.md"
[[ $("$WORK_DIR/$ASSET" --version) == "ibis ${TAG#v}" ]] || fail 'Binary version mismatch.'

install_files() (
    set -euo pipefail
    trap '' PIPE
    if [[ ${IBIS_ELEVATE:-} == gui ]]; then trap '' HUP INT TERM; fi
    # This function runs in a subshell. Keep transaction state in that scope:
    # Bash 3.2 discards function locals before running its EXIT trap.
    work="$1" prefix="$2" digest="$3" stage="" destination="" index=0 committed=0 rollback_failed=0
    lock="$prefix/.ibis-install-lock"
    destinations=(
        "$prefix/share/applications/ibis.desktop"
        "$prefix/share/icons/hicolor/256x256/apps/ibis.png"
        "$prefix/share/doc/ibis/linux-dependencies.md"
        "$prefix/bin/ibis"
    )
    sources=(ibis.desktop ibis.png linux-dependencies.md ibis-linux-x86_64)
    stages=()
    mkdir -p "$prefix"
    mkdir "$lock" || { echo "Another install is active. If none is, remove $lock and try again." >&2; exit 1; }
    # Invoked indirectly by the EXIT trap below; ShellCheck misses this nested callback.
    # shellcheck disable=SC2317,SC2329
    cleanup_install() {
        local status=$?
        trap - EXIT
        if [[ ${IBIS_ELEVATE:-} == gui ]]; then trap '' HUP INT TERM; else trap - HUP INT TERM; fi
        if (( ! committed )); then
            for (( index=${#stages[@]}-1; index>=0; index-- )); do
                stage="${stages[index]}"
                destination="${destinations[index]}"
                # A missing staged file means its rename has taken place.
                if [[ -e "$stage/ready" && ! -e "$stage/new" ]]; then
                    if [[ -e "$stage/old" || -L "$stage/old" ]]; then
                        mv -Tf "$stage/old" "$destination" || rollback_failed=1
                    else
                        rm -f "$destination" || rollback_failed=1
                    fi
                fi
            done
        fi
        if (( rollback_failed )); then
            echo "Rollback failed. Restore the files from the backups in ${stages[*]}, then remove $lock." >&2
            exit 1
        fi
        # A leftover backup is harmless, but a leftover lock blocks every later install.
        for stage in "${stages[@]}"; do rm -rf "$stage" || echo "Warning: could not remove $stage" >&2; done
        rmdir "$lock" || echo "Warning: could not remove $lock. Remove it before installing again." >&2
        exit "$status"
    }
    trap cleanup_install EXIT
    if [[ ${IBIS_ELEVATE:-} != gui ]]; then trap 'exit 1' HUP INT TERM; fi
    # Stage beside each destination so every replacement is a same-filesystem rename.
    for index in "${!destinations[@]}"; do
        destination="${destinations[index]}"
        [[ ! -d "$destination" ]] || { echo "Not a file: $destination" >&2; exit 1; }
        mkdir -p "$(dirname "$destination")"
        stage="$(mktemp -d "$(dirname "$destination")/.ibis-update.XXXXXX")"
        stages+=("$stage")
        if [[ -e "$destination" || -L "$destination" ]]; then
            cp -a "$destination" "$stage/old"
        fi
        local mode=644
        (( index != 3 )) || mode=755
        install -m "$mode" "$work/${sources[index]}" "$stage/new"
        touch "$stage/ready"
    done
    [[ $(sha256sum "${stages[3]}/new" | cut -d " " -f1) == "$digest" ]] || { echo "Staged binary digest mismatch." >&2; exit 1; }
    for index in "${!destinations[@]}"; do
        mv -Tf "${stages[index]}/new" "${destinations[index]}"
    done
    committed=1
    if command -v update-desktop-database >/dev/null; then
        update-desktop-database "$prefix/share/applications" || echo 'Warning: could not refresh the desktop database.' >&2
    fi
    if command -v gtk-update-icon-cache >/dev/null; then
        gtk-update-icon-cache -q -t "$prefix/share/icons/hicolor" || echo 'Warning: could not refresh the icon cache.' >&2
    fi
)

# Replacements require write/search permission on their parent directories.
# For missing directories, check the nearest existing ancestor instead.
needs_admin() {
    local directory
    for directory in "$PREFIX" "$PREFIX/bin" "$PREFIX/share/applications" \
        "$PREFIX/share/icons/hicolor/256x256/apps" "$PREFIX/share/doc/ibis"; do
        while [[ ! -e "$directory" ]]; do directory="$(dirname "$directory")"; done
        [[ -d "$directory" && -w "$directory" && -x "$directory" ]] || return 0
    done
    return 1
}

# ibis's in-app updater sets IBIS_ELEVATE=gui. There is no terminal for
# sudo then, so pkexec shows the desktop's own password prompt instead.
as_admin() {
    if [[ "${IBIS_ELEVATE:-}" == gui ]]; then
        command -v pkexec >/dev/null || {
            echo "pkexec (polkit) is needed to ask for your password. Run the install command in a terminal instead." >&2
            exit 1
        }
        say "Waiting for the system password dialog…"
        local status=0
        pkexec "$@" || status=$?
        # pkexec uses 126 when the prompt is dismissed and 127 when it cannot ask,
        # for example because no polkit authentication agent is running.
        case "$status" in
            126) echo 'Permission was not granted.' >&2; exit 126 ;;
            127) echo 'Could not ask for your password. Start a polkit authentication agent, or run the install command in a terminal.' >&2; exit 1 ;;
        esac
        return "$status"
    fi
    command -v sudo >/dev/null || { echo "sudo is needed to write $PREFIX" >&2; exit 1; }
    sudo "$@"
}

if [[ ${IBIS_ELEVATE:-} == gui ]]; then trap '' HUP INT TERM; fi
printf 'Installing to %s...\n' "$PREFIX"
trap '' PIPE
if needs_admin; then
    as_admin "$(command -v bash)" -c "set -euo pipefail; IBIS_ELEVATE=\"${IBIS_ELEVATE:-}\"; $(declare -f install_files); install_files \"\$1\" \"\$2\" \"\$3\"" bash "$WORK_DIR" "$PREFIX" "$DIGEST"
else
    install_files "$WORK_DIR" "$PREFIX" "$DIGEST"
fi
say "Installed ibis ${TAG#v} to $PREFIX."

case ":$PATH:" in *":$PREFIX/bin:"*) ;; *) say "Add $PREFIX/bin to PATH to run ibis from a terminal." ;; esac
