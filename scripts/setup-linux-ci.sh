#!/usr/bin/env bash
# Ubuntu 24.04 CI host setup. Not run by the user-facing release installer.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt_opts=(
    -o Acquire::Retries=3
    -o Acquire::http::Timeout=30
    -o Acquire::https::Timeout=30
)
sudo -E apt-get "${apt_opts[@]}" update
sudo -E apt-get "${apt_opts[@]}" install -y \
    -o Dpkg::Options::="--force-confdef" \
    -o Dpkg::Options::="--force-confold" \
    build-essential clang cmake pkg-config curl ca-certificates \
    desktop-file-utils shellcheck libfontconfig-dev libgl1-mesa-dev libmpv-dev \
    libwayland-dev libx11-dev libxcb-shape0-dev libxcb-xfixes0-dev \
    libxcursor-dev libxi-dev libxkbcommon-dev libxrandr-dev \
    libheif-dev libheif-plugin-libde265 libheif-plugin-aomdec \
    libturbojpeg0-dev libjpeg-dev libbrotli-dev liblcms2-dev zlib1g-dev \
    libglib2.0-dev libsqlite3-dev \
    ffmpeg libimage-exiftool-perl
if ! pkg-config --atleast-version=0.22 libraw; then
    if [[ -n "${LIBRAW_CACHE_DIR:-}" && -f "${LIBRAW_CACHE_DIR}/usr/local/lib/pkgconfig/libraw.pc" ]]; then
        sudo cp -a --no-preserve=ownership "${LIBRAW_CACHE_DIR}/usr/local/." /usr/local/
    else
        (
            work=$(mktemp -d -t ibis-libraw.XXXXXX)
            trap 'rm -rf "$work"' EXIT
            curl -fLsS --retry 3 --connect-timeout 30 --max-time 300 https://www.libraw.org/data/LibRaw-0.22.2.tar.gz -o "$work/libraw.tar.gz"
            (cd "$work" && printf '%s  libraw.tar.gz\n' de86b035655accff8d4010f1a221fdf50d353cb7b1422ba26f14a0db92612cfa | sha256sum -c -)
            tar -xzf "$work/libraw.tar.gz" -C "$work"
            cd "$work/LibRaw-0.22.2"
            ./configure --prefix=/usr/local --disable-static --disable-examples
            make -j"$(nproc)"
            if [[ -n "${LIBRAW_CACHE_DIR:-}" ]]; then
                rm -rf "${LIBRAW_CACHE_DIR}"
                mkdir -p "${LIBRAW_CACHE_DIR}"
                make DESTDIR="${LIBRAW_CACHE_DIR}" install
                sudo cp -a --no-preserve=ownership "${LIBRAW_CACHE_DIR}/usr/local/." /usr/local/
            else
                sudo make install
            fi
        )
    fi
    sudo ldconfig
fi
# Build static libjxl (+ bundled static highway) so Linux release binaries do not
# hard-link Ubuntu 24.04's libjxl.so.0.7 SONAME, which differs across distros.
if ! [[ -f /usr/local/lib/libjxl.a && -f /usr/local/lib/libjxl_threads.a && -f /usr/local/lib/pkgconfig/libjxl.pc ]]; then
    if [[ -n "${LIBJXL_CACHE_DIR:-}" && -f "${LIBJXL_CACHE_DIR}/usr/local/lib/libjxl.a" && -f "${LIBJXL_CACHE_DIR}/usr/local/lib/pkgconfig/libjxl.pc" ]]; then
        sudo cp -a --no-preserve=ownership "${LIBJXL_CACHE_DIR}/usr/local/." /usr/local/
    else
        (
            work=$(mktemp -d -t ibis-libjxl.XXXXXX)
            trap 'rm -rf "$work"' EXIT
            curl -fLsS --retry 3 --connect-timeout 30 --max-time 300 \
                https://github.com/libjxl/libjxl/archive/refs/tags/v0.11.2.tar.gz -o "$work/libjxl.tar.gz"
            curl -fLsS --retry 3 --connect-timeout 30 --max-time 300 \
                https://github.com/google/highway/archive/refs/tags/1.2.0.tar.gz -o "$work/highway.tar.gz"
            (
                cd "$work"
                printf '%s  libjxl.tar.gz\n%s  highway.tar.gz\n' \
                    ab38928f7f6248e2a98cc184956021acb927b16a0dee71b4d260dc040a4320ea \
                    7e0be78b8318e8bdbf6fa545d2ecb4c90f947df03f7aadc42c1967f019e63343 | sha256sum -c -
            )
            mkdir -p "$work/libjxl" "$work/libjxl/third_party/highway"
            tar -xzf "$work/libjxl.tar.gz" -C "$work/libjxl" --strip-components=1
            tar -xzf "$work/highway.tar.gz" -C "$work/libjxl/third_party/highway" --strip-components=1
            cmake -S "$work/libjxl" -B "$work/build" \
                -DCMAKE_BUILD_TYPE=Release \
                -DCMAKE_INSTALL_PREFIX=/usr/local \
                -DCMAKE_INSTALL_LIBDIR=lib \
                -DCMAKE_POSITION_INDEPENDENT_CODE=ON \
                -DBUILD_SHARED_LIBS=OFF \
                -DBUILD_TESTING=OFF \
                -DJPEGXL_ENABLE_TOOLS=OFF \
                -DJPEGXL_ENABLE_JPEGLI=OFF \
                -DJPEGXL_ENABLE_DOXYGEN=OFF \
                -DJPEGXL_ENABLE_MANPAGES=OFF \
                -DJPEGXL_ENABLE_BENCHMARK=OFF \
                -DJPEGXL_ENABLE_EXAMPLES=OFF \
                -DJPEGXL_BUNDLE_LIBPNG=OFF \
                -DJPEGXL_ENABLE_JNI=OFF \
                -DJPEGXL_ENABLE_SJPEG=OFF \
                -DJPEGXL_ENABLE_OPENEXR=OFF \
                -DJPEGXL_ENABLE_SKCMS=OFF \
                -DJPEGXL_FORCE_SYSTEM_BROTLI=ON \
                -DJPEGXL_FORCE_SYSTEM_LCMS2=ON
            cmake --build "$work/build" -j"$(nproc)"
            if [[ -n "${LIBJXL_CACHE_DIR:-}" ]]; then
                rm -rf "${LIBJXL_CACHE_DIR}"
                mkdir -p "${LIBJXL_CACHE_DIR}"
                DESTDIR="${LIBJXL_CACHE_DIR}" cmake --install "$work/build"
                sed -i 's/^Requires: lcms2$/Requires: lcms2 libhwy/' "${LIBJXL_CACHE_DIR}/usr/local/lib/pkgconfig/libjxl_cms.pc"
                grep -q '^Requires:.*libhwy' "${LIBJXL_CACHE_DIR}/usr/local/lib/pkgconfig/libjxl_cms.pc"
                sudo cp -a --no-preserve=ownership "${LIBJXL_CACHE_DIR}/usr/local/." /usr/local/
            else
                sudo cmake --install "$work/build"
                sudo sed -i 's/^Requires: lcms2$/Requires: lcms2 libhwy/' /usr/local/lib/pkgconfig/libjxl_cms.pc
                grep -q '^Requires:.*libhwy' /usr/local/lib/pkgconfig/libjxl_cms.pc
            fi
        )
    fi
fi
bash "$(dirname "$0")/check-linux-deps.sh" --build
