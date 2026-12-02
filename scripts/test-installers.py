#!/usr/bin/env python3
"""Black-box smoke tests for the Unix release installers."""
from __future__ import annotations

import hashlib
import json
import os
import pathlib
import shutil
import stat
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
LINUX_INSTALLER = ROOT / "scripts" / "install-linux.sh"
MACOS_INSTALLER = ROOT / "scripts" / "install-macos.sh"
COMMIT = "a" * 40
PNG_BYTES = b"\x89PNG\r\n\x1a\n" + b"\x00" * 16


def write_exec(path: pathlib.Path, content: str) -> None:
    path.write_text(content, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def make_release(
    asset_name: str,
    digest: str,
    size: int,
    *,
    tag: str = "v1.2.3",
    draft: bool = False,
    prerelease: bool = False,
    extra_assets: list[dict] | None = None,
) -> dict:
    assets = [{"name": asset_name, "state": "uploaded", "digest": f"sha256:{digest}", "size": size}]
    if extra_assets:
        assets.extend(extra_assets)
    return {
        "tag_name": tag,
        "target_commitish": COMMIT,
        "draft": draft,
        "prerelease": prerelease,
        "assets": assets,
    }


def build_linux_fixture(
    tmp: pathlib.Path,
    *,
    release_data: dict | None = None,
    binary_version: str = "1.2.3",
    corrupt_download: bool = False,
    hide_python3: bool = False,
) -> tuple[pathlib.Path, dict[str, str]]:
    prefix = tmp / "prefix"
    stubs = tmp / "stubs"
    fixtures = tmp / "fixtures"
    stubs.mkdir()
    fixtures.mkdir()

    binary_bytes = f"#!/bin/sh\necho 'ibis {binary_version}'\n".encode("utf-8")
    digest = hashlib.sha256(binary_bytes).hexdigest()
    if release_data is None:
        release_data = make_release("ibis-linux-x86_64", digest, len(binary_bytes))

    (fixtures / "release.json").write_text(json.dumps(release_data), encoding="utf-8")
    (fixtures / "ibis-linux-x86_64").write_bytes(
        b"corrupted" + binary_bytes[9:] if corrupt_download else binary_bytes
    )
    (fixtures / "ibis.desktop").write_text(
        "[Desktop Entry]\nType=Application\nName=ibis\nExec=ibis %F\nIcon=ibis\n",
        encoding="utf-8",
    )
    (fixtures / "appicon.png").write_bytes(PNG_BYTES)
    (fixtures / "check-linux-deps.sh").write_text("#!/usr/bin/env bash\nexit 0\n", encoding="utf-8")
    (fixtures / "README.md").write_text("# Dependencies\n", encoding="utf-8")

    write_exec(
        stubs / "uname",
        '#!/bin/sh\ncase "$1" in -s) echo Linux;; -m) echo x86_64;; *) echo Linux;; esac\n',
    )
    write_exec(
        stubs / "curl",
        f"""#!/bin/sh
out=""
url=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o) out="$2"; shift 2 ;;
        -w|--max-time|--speed-limit|--speed-time|--retry|--retry-delay|--retry-max-time|--proto|--proto-redir|--connect-timeout|--max-filesize) shift 2 ;;
        -*) shift ;;
        *) url="$1"; shift ;;
    esac
done
case "$url" in
    *"/releases/latest"|*"/releases/tags/"*) cp "{fixtures}/release.json" "$out" ;;
    *"/releases/download/"*) cp "{fixtures}/ibis-linux-x86_64" "$out" ;;
    *"/packaging/ibis.desktop") cp "{fixtures}/ibis.desktop" "$out" ;;
    *"/ui/assets/appicon.png") cp "{fixtures}/appicon.png" "$out" ;;
    *"/scripts/check-linux-deps.sh") cp "{fixtures}/check-linux-deps.sh" "$out" ;;
    *"/packaging/README.md") cp "{fixtures}/README.md" "$out" ;;
    *) printf '404'; exit 0 ;;
esac
printf '200'
""",
    )
    # No-op optional desktop tools so tests never mutate host caches.
    for tool in ("desktop-file-validate", "update-desktop-database", "gtk-update-icon-cache"):
        write_exec(stubs / tool, "#!/bin/sh\nexit 0\n")

    if sys.platform == "darwin":
        # BSD mv lacks GNU -T; strip -Tf -> -f so the Linux script runs locally on macOS.
        write_exec(
            stubs / "mv",
            '#!/bin/sh\nif [ "${1:-}" = "-Tf" ]; then shift; exec /bin/mv -f "$@"; fi\nexec /bin/mv "$@"\n',
        )
        if not shutil.which("sha256sum"):
            write_exec(stubs / "sha256sum", '#!/bin/sh\nexec shasum -a 256 "$@"\n')

    if hide_python3:
        # Build a minimal PATH without python3 to force the jq fallback.
        bin_dir = tmp / "no-py-bin"
        bin_dir.mkdir()
        for tool in (
            "bash", "sh", "jq", "mktemp", "rm", "wc", "cut", "head", "grep",
            "od", "tr", "chmod", "mkdir", "dirname", "cp", "mv", "rmdir",
            "touch", "install", "sha256sum", "shasum", "env",
        ):
            found = shutil.which(tool)
            if found:
                os.symlink(found, bin_dir / tool)
        path_env = f"{stubs}:{bin_dir}"
    else:
        path_env = f"{stubs}:{os.environ.get('PATH', '')}"

    env = {"PATH": path_env, "HOME": str(tmp)}
    return prefix, env


def run_linux_installer(prefix: pathlib.Path, env: dict[str, str], tag: str = "latest") -> subprocess.CompletedProcess:
    return subprocess.run(
        ["bash", str(LINUX_INSTALLER), "X0RA/Ibis", str(prefix), tag],
        env=env,
        capture_output=True,
        text=True,
    )


def test_linux_happy_path(hide_python3: bool = False) -> None:
    with tempfile.TemporaryDirectory() as td:
        tmp = pathlib.Path(td)
        prefix, env = build_linux_fixture(tmp, hide_python3=hide_python3)
        res = run_linux_installer(prefix, env)
        assert res.returncode == 0, f"install failed (hide_python3={hide_python3}): {res.stderr}"
        assert f"Installing to {prefix}..." in res.stdout
        assert (prefix / "bin" / "ibis").is_file()
        assert (prefix / "share" / "applications" / "ibis.desktop").is_file()
        assert (prefix / "share" / "icons" / "hicolor" / "256x256" / "apps" / "ibis.png").read_bytes() == PNG_BYTES
        assert (prefix / "share" / "doc" / "ibis" / "linux-dependencies.md").is_file()


def test_linux_preserves_existing_on_failure() -> None:
    sentinel = b"#!/bin/sh\necho 'ibis 0.9.0'\n"

    # 1. Corrupt download digest
    with tempfile.TemporaryDirectory() as td:
        tmp = pathlib.Path(td)
        prefix, env = build_linux_fixture(tmp, corrupt_download=True)
        (prefix / "bin").mkdir(parents=True)
        (prefix / "bin" / "ibis").write_bytes(sentinel)
        res = run_linux_installer(prefix, env)
        assert res.returncode != 0
        assert "digest mismatch" in res.stderr.lower()
        assert (prefix / "bin" / "ibis").read_bytes() == sentinel

    # 2. Binary --version mismatch
    with tempfile.TemporaryDirectory() as td:
        tmp = pathlib.Path(td)
        prefix, env = build_linux_fixture(tmp, binary_version="9.9.9")
        (prefix / "bin").mkdir(parents=True)
        (prefix / "bin" / "ibis").write_bytes(sentinel)
        res = run_linux_installer(prefix, env)
        assert res.returncode != 0
        assert "version mismatch" in res.stderr.lower()
        assert (prefix / "bin" / "ibis").read_bytes() == sentinel

    # 3. Invalid metadata cases
    bad_digest = "0" * 64
    invalid_cases = [
        make_release("ibis-linux-x86_64", bad_digest, 32, draft=True),
        make_release("ibis-linux-x86_64", bad_digest, 32, prerelease=True),
        make_release("ibis-linux-x86_64", "not-a-digest", 32),
        make_release(
            "ibis-linux-x86_64",
            bad_digest,
            32,
            extra_assets=[{"name": "ibis-linux-x86_64", "state": "uploaded", "digest": f"sha256:{bad_digest}", "size": 32}],
        ),
    ]
    for bad_release in invalid_cases:
        with tempfile.TemporaryDirectory() as td:
            tmp = pathlib.Path(td)
            prefix, env = build_linux_fixture(tmp, release_data=bad_release)
            (prefix / "bin").mkdir(parents=True)
            (prefix / "bin" / "ibis").write_bytes(sentinel)
            res = run_linux_installer(prefix, env)
            assert res.returncode != 0, f"expected failure for {bad_release}"
            assert (prefix / "bin" / "ibis").read_bytes() == sentinel


def test_macos_jxa_parser() -> None:
    if sys.platform != "darwin" or not shutil.which("osascript"):
        return
    src = MACOS_INSTALLER.read_text(encoding="utf-8")
    start = src.index("parse_release()")
    end = src.index("\nresolve()")
    fn_def = src[start:end]

    def run_parse(release_obj: dict, requested_tag: str = "latest") -> subprocess.CompletedProcess:
        with tempfile.TemporaryDirectory() as td:
            json_path = pathlib.Path(td) / "release.json"
            json_path.write_text(json.dumps(release_obj), encoding="utf-8")
            script = f'set -euo pipefail\nTAG="{requested_tag}"\nASSET="ibis-macos-arm64.dmg"\n{fn_def}\nparse_release "{json_path}"\n'
            return subprocess.run(["bash", "-c", script], capture_output=True, text=True)

    digest = "b" * 64
    ok = run_parse(make_release("ibis-macos-arm64.dmg", digest, 1024))
    assert ok.returncode == 0, f"JXA parse failed: {ok.stderr}"
    assert ok.stdout.strip().splitlines() == ["v1.2.3", digest, "1024"]

    assert run_parse(make_release("ibis-macos-arm64.dmg", digest, 1024), requested_tag="v1.2.3").returncode == 0
    assert run_parse(make_release("ibis-macos-arm64.dmg", digest, 1024), requested_tag="v1.2.4").returncode != 0
    assert run_parse(make_release("ibis-macos-arm64.dmg", digest, 1024, draft=True)).returncode != 0
    assert run_parse(make_release("ibis-macos-arm64.dmg", digest, 1024, prerelease=True)).returncode != 0
    assert run_parse(make_release("ibis-macos-arm64.dmg", "short", 1024)).returncode != 0


def main() -> None:
    test_linux_happy_path(hide_python3=False)
    if shutil.which("jq"):
        test_linux_happy_path(hide_python3=True)
    test_linux_preserves_existing_on_failure()
    test_macos_jxa_parser()
    print("All installer tests passed.")


if __name__ == "__main__":
    main()
