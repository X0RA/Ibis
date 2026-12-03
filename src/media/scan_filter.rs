//! Fast pre-filtering for folder scans so non-media files are skipped before metadata decoding.
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum ScanFilter {
    /// Inspect file headers (magic bytes) to discover media regardless of filename extension
    #[default]
    MagicBytes,
    /// Match files by photo and video filename extensions without opening non-media files
    Extension,
}

/// Filename marker for in-flight conversion temporary files (excluded from scans & watchers).
pub const CONVERT_TEMP_MARKER: &str = ".ibis-convert-tmp.";

/// Skip VCS metadata directories, OS junk directories, macOS AppleDouble / Finder metadata files,
/// and Ibis's own conversion temporary files.
pub fn is_excluded_entry_name(name: &OsStr, is_dir: bool) -> bool {
    let Some(text) = name.to_str() else {
        return false;
    };
    if is_dir {
        matches!(
            text,
            ".git"
                | ".hg"
                | ".svn"
                | ".Spotlight-V100"
                | ".fseventsd"
                | ".Trashes"
                | ".TemporaryItems"
                | ".DocumentRevisions-V100"
                | "__pycache__"
                | "node_modules"
        )
    } else {
        text == ".DS_Store" || text.starts_with("._") || text.contains(CONVERT_TEMP_MARKER)
    }
}

/// Return whether `path` should be inspected by the metadata decoder under `filter`.
pub fn matches_file(path: &Path, filter: ScanFilter) -> io::Result<bool> {
    match filter {
        ScanFilter::Extension => Ok(has_media_extension(path)),
        ScanFilter::MagicBytes => matches_magic_file(path),
    }
}

pub fn has_media_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(OsStr::to_str) else {
        return false;
    };
    if ext.len() > 8 || !ext.is_ascii() {
        return false;
    }
    let lower = ext.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        // Common & web images
        "jpg"
            | "jpeg"
            | "jpe"
            | "jfif"
            | "png"
            | "apng"
            | "gif"
            | "webp"
            | "heic"
            | "heif"
            | "hif"
            | "heics"
            | "heifs"
            | "avif"
            | "avifs"
            | "jxl"
            | "tif"
            | "tiff"
            | "bmp"
            | "dib"
            // HDR, pro, editor, icon, & legacy images
            | "jp2"
            | "j2k"
            | "j2c"
            | "jpf"
            | "jpx"
            | "jpm"
            | "jxr"
            | "wdp"
            | "hdp"
            | "ico"
            | "cur"
            | "icns"
            | "psd"
            | "psb"
            | "exr"
            | "hdr"
            | "dpx"
            | "pfm"
            | "tga"
            | "dds"
            | "qoi"
            | "sgi"
            | "rgb"
            | "svg"
            | "svgz"
            | "pbm"
            | "pgm"
            | "ppm"
            | "pnm"
            | "pam"
            | "pcx"
            | "pict"
            | "pct"
            | "pic"
            | "jng"
            | "mng"
            | "fits"
            | "fit"
            | "fts"
            | "jbg"
            | "jbig"
            | "ras"
            | "bpg"
            | "flif"
            // Camera RAW
            | "dng"
            | "cr2"
            | "cr3"
            | "crw"
            | "nef"
            | "nrw"
            | "arw"
            | "sr2"
            | "srf"
            | "orf"
            | "rw2"
            | "rwl"
            | "raf"
            | "pef"
            | "x3f"
            | "mrw"
            | "srw"
            | "3fr"
            | "fff"
            | "iiq"
            | "dcr"
            | "kdc"
            | "k25"
            | "erf"
            | "mef"
            | "mos"
            | "raw"
            | "gpr"
            | "ari"
            | "bay"
            | "cap"
            | "cs1"
            | "drf"
            | "eip"
            | "mdc"
            | "ori"
            | "ptx"
            | "pxn"
            | "r3d"
            | "rwz"
            // Video containers
            | "mp4"
            | "m4v"
            | "mov"
            | "qt"
            | "3gp"
            | "3g2"
            | "mkv"
            | "webm"
            | "avi"
            | "wmv"
            | "asf"
            | "flv"
            | "f4v"
            | "mpg"
            | "mpeg"
            | "mpe"
            | "mpv"
            | "m2v"
            | "vob"
            | "ts"
            | "mts"
            | "m2ts"
            | "mxf"
            | "ogv"
            | "rm"
            | "rmvb"
            | "dv"
            | "divx"
            | "insv"
            | "lrv"
    )
}

fn matches_magic_file(path: &Path) -> io::Result<bool> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    let mut buf = [0u8; 256];
    let n = read_prefix(&mut file, &mut buf)?;
    if n == 0 {
        return Ok(false);
    }
    let header = &buf[..n];
    if matches_magic_bytes(header) {
        return Ok(true);
    }
    // Classic Macintosh PICT files have a 512-byte preamble (often all zeroes)
    // followed by size, bounding rect, and version opcode (0x0011 0x02FF or 0x1101).
    if n >= 16 && header[..16].iter().all(|&b| b == 0) {
        let mut pict = [0u8; 16];
        if file.seek(SeekFrom::Start(512)).is_ok() && read_prefix(&mut file, &mut pict)? >= 14 {
            // Offset 522..524 is 0x0011 (v2) + 0x02FF, or 0x1101 (v1).
            if pict[10..14] == [0x00, 0x11, 0x02, 0xFF] || pict[10..12] == [0x11, 0x01] {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn read_prefix(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(total)
}

pub fn matches_magic_bytes(buf: &[u8]) -> bool {
    if buf.len() < 2 {
        return false;
    }

    // JPEG (SOI + marker)
    if buf.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return true;
    }
    // PNG / APNG
    if buf.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return true;
    }
    // GIF
    if buf.starts_with(b"GIF87a") || buf.starts_with(b"GIF89a") {
        return true;
    }
    // BMP (require zeroed reserved header bytes at 6..10 to avoid matching plain text "BM...")
    if buf.len() >= 14 && &buf[0..2] == b"BM" && buf[6..10] == [0, 0, 0, 0] {
        return true;
    }
    // RIFF containers: WebP and AVI
    if buf.len() >= 12 && &buf[0..4] == b"RIFF" && matches!(&buf[8..12], b"WEBP" | b"AVI ") {
        return true;
    }
    // TIFF / BigTIFF & TIFF-based camera RAWs (DNG, NEF, ARW, CR2, PEF, GPR, SR2, SRF, ERF, etc.)
    if buf.starts_with(&[b'I', b'I', 0x2A, 0x00])
        || buf.starts_with(&[b'M', b'M', 0x00, 0x2A])
        || buf.starts_with(&[b'I', b'I', 0x2B, 0x00])
        || buf.starts_with(&[b'M', b'M', 0x00, 0x2B])
    {
        return true;
    }
    // ISO-BMFF (HEIC, HEIF, AVIF, CR3, MP4, MOV, M4V, 3GP, 3G2, F4V, MJP2)
    if buf.len() >= 12 && &buf[4..8] == b"ftyp" {
        let major = &buf[8..12];
        // Exclude pure audio ISO-BMFF brands (M4A/M4B/M4P/F4A/F4B).
        return !matches!(major, b"M4A " | b"M4B " | b"M4P " | b"F4A " | b"F4B ");
    }
    // Classic QuickTime MOV without an initial `ftyp` box
    if buf.len() >= 8 && matches!(&buf[4..8], b"moov" | b"mdat" | b"wide" | b"pnot") && {
        let size = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
        size == 1 || size >= 8
    } {
        return true;
    }
    // JPEG XL (bare codestream or ISOBMFF container)
    if buf.starts_with(&[0xFF, 0x0A])
        || buf.starts_with(&[
            0x00, 0x00, 0x00, 0x0C, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A,
        ])
    {
        return true;
    }
    // JPEG 2000 (JP2 container or J2K codestream)
    if buf.starts_with(&[0xFF, 0x4F, 0xFF, 0x51])
        || buf.starts_with(&[
            0x00, 0x00, 0x00, 0x0C, b'j', b'P', b' ', b' ', 0x0D, 0x0A, 0x87, 0x0A,
        ])
    {
        return true;
    }
    // JPEG XR (JXR / WDP / HDP)
    if buf.starts_with(&[b'I', b'I', 0xBC, 0x01]) {
        return true;
    }

    // Non-TIFF Camera RAW formats
    // Canon CRW (CIFF)
    if buf.len() >= 14 && (&buf[0..2] == b"II" || &buf[0..2] == b"MM") && &buf[6..14] == b"HEAPCCDR"
    {
        return true;
    }
    // Fujifilm RAF
    if buf.starts_with(b"FUJIFILMCCD-RAW ") {
        return true;
    }
    // Minolta MRW
    if buf.starts_with(&[0x00, b'M', b'R', b'M']) {
        return true;
    }
    // Olympus ORF
    if buf.starts_with(b"IIRO") || buf.starts_with(b"MMOR") || buf.starts_with(b"IIRS") {
        return true;
    }
    // Panasonic RW2 / RAW
    if buf.starts_with(&[b'I', b'I', 0x55, 0x00]) {
        return true;
    }
    // Sigma X3F
    if buf.starts_with(b"FOVb") {
        return true;
    }

    // Video containers (non-ISOBMFF / non-AVI)
    // Matroska / WebM (EBML)
    if buf.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return true;
    }
    // Flash Video (FLV)
    if buf.starts_with(&[b'F', b'L', b'V', 0x01]) {
        return true;
    }
    // ASF / WMV
    if buf.starts_with(&[
        0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE,
        0x6C,
    ]) {
        return true;
    }
    // MPEG-PS / MPEG-1/2 video
    if buf.starts_with(&[0x00, 0x00, 0x01, 0xBA]) || buf.starts_with(&[0x00, 0x00, 0x01, 0xB3]) {
        return true;
    }
    // MPEG-TS (188-byte packets) and AVCHD / Blu-ray M2TS (192-byte packets)
    if (buf.len() >= 189 && buf[0] == 0x47 && buf[188] == 0x47)
        || (buf.len() >= 197 && buf[4] == 0x47 && buf[196] == 0x47)
    {
        return true;
    }
    // Ogg video (Theora / Ogg Skeleton / VP8)
    if buf.starts_with(b"OggS")
        && (contains_bytes(buf, b"theora")
            || contains_bytes(buf, b"fishead")
            || contains_bytes(buf, b"OVP80"))
    {
        return true;
    }
    // RealMedia
    if buf.starts_with(b".RMF") {
        return true;
    }
    // MXF
    if buf.starts_with(&[0x06, 0x0E, 0x2B, 0x34, 0x02, 0x05, 0x01, 0x01]) {
        return true;
    }

    // Pro / HDR / editor / icon / legacy image formats
    // Photoshop PSD / PSB
    if buf.starts_with(&[b'8', b'B', b'P', b'S', 0x00, 0x01])
        || buf.starts_with(&[b'8', b'B', b'P', b'S', 0x00, 0x02])
    {
        return true;
    }
    // OpenEXR
    if buf.starts_with(&[0x76, 0x2F, 0x31, 0x01]) {
        return true;
    }
    // Radiance HDR
    if buf.starts_with(b"#?RADIANCE") || buf.starts_with(b"#?RGBE") {
        return true;
    }
    // DPX
    if buf.starts_with(b"SDPX") || buf.starts_with(b"XPDS") {
        return true;
    }
    // QOI
    if buf.starts_with(b"qoif") {
        return true;
    }
    // DDS
    if buf.starts_with(b"DDS ") {
        return true;
    }
    // Apple ICNS
    if buf.starts_with(b"icns") {
        return true;
    }
    // JNG / MNG
    if buf.starts_with(&[0x8B, b'J', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
        || buf.starts_with(&[0x8A, b'M', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
    {
        return true;
    }
    // BPG / FLIF
    if buf.starts_with(&[b'B', b'P', b'G', 0xFB]) || buf.starts_with(b"FLIF") {
        return true;
    }
    // Netpbm (PBM/PGM/PPM/PAM/PFM)
    if buf.len() >= 3
        && buf[0] == b'P'
        && matches!(buf[1], b'1'..=b'7' | b'F' | b'f')
        && buf[2].is_ascii_whitespace()
    {
        return true;
    }
    // FITS
    if buf.starts_with(b"SIMPLE  =") {
        return true;
    }
    // Sun Raster
    if buf.starts_with(&[0x59, 0xA6, 0x6A, 0x95]) {
        return true;
    }
    // SGI RGB
    if buf.len() >= 4
        && buf[0] == 0x01
        && buf[1] == 0xDA
        && buf[2] <= 1
        && (buf[3] == 1 || buf[3] == 2)
    {
        return true;
    }
    // PCX
    if buf.len() >= 4
        && buf[0] == 0x0A
        && matches!(buf[1], 0 | 2 | 3 | 4 | 5)
        && buf[2] <= 1
        && matches!(buf[3], 1 | 2 | 4 | 8)
    {
        return true;
    }
    // Windows ICO / CUR or JBIG BIE
    if buf.len() >= 6
        && (buf.starts_with(&[0x00, 0x00, 0x01, 0x00])
            || buf.starts_with(&[0x00, 0x00, 0x02, 0x00]))
    {
        let count = u16::from_le_bytes([buf[4], buf[5]]);
        if count > 0 {
            return true;
        }
        // JBIG BIE header: dl=0, d=0, p=1, filler=0, xd/yd/l0 > 0 (big-endian)
        if buf.len() >= 20 && buf.starts_with(&[0x00, 0x00, 0x01, 0x00]) {
            let xd = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
            let yd = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
            let l0 = u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]);
            if xd > 0 && yd > 0 && l0 > 0 {
                return true;
            }
        }
    }
    // Truevision TGA (no fixed magic; validate color-map type, image type, dimensions, and bpp)
    if buf.len() >= 18
        && buf[1] <= 1
        && matches!(buf[2], 1 | 2 | 3 | 9 | 10 | 11)
        && (buf[1] != 0 || buf[3..8] == [0; 5])
        && matches!(buf[16], 8 | 15 | 16 | 24 | 32)
        && u16::from_le_bytes([buf[12], buf[13]]) > 0
        && u16::from_le_bytes([buf[14], buf[15]]) > 0
    {
        return true;
    }
    // SVG (either direct <svg or XML prolog followed by <svg)
    let trimmed = trim_leading_bom_and_ws(buf);
    starts_with_ignore_ascii_case(trimmed, b"<svg")
        || (starts_with_ignore_ascii_case(trimmed, b"<?xml")
            && contains_ignore_ascii_case(trimmed, b"<svg"))
}

fn trim_leading_bom_and_ws(mut bytes: &[u8]) -> &[u8] {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        bytes = rest;
    }
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn starts_with_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .get(..needle.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(needle))
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn contains_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn rejects_code_text_and_non_media_files() {
        let samples: &[(&str, &[u8])] = &[
            (
                "main.py",
                b"#!/usr/bin/env python3\nimport os\nprint('hello')\n",
            ),
            ("README.md", b"# Ibis\nA photo browser.\n"),
            ("notes.txt", b"BM is not a bitmap file\n"),
            ("code.rs", b"pub fn main() {}\n"),
            ("data.json", b"{\"hello\": \"world\"}\n"),
            ("page.html", b"<!DOCTYPE html><html><body>hi</body></html>"),
            ("config.xml", b"<?xml version=\"1.0\"?><config/>"),
            ("doc.pdf", b"%PDF-1.7\n1 0 obj\n"),
            ("archive.zip", b"PK\x03\x04\x14\x00\x00\x00"),
            ("audio.m4a", b"\x00\x00\x00\x20ftypM4A \x00\x00\x00\x00M4A "),
            ("appledouble", b"\x00\x05\x16\x07\x00\x02\x00\x00Mac OS X"),
            ("empty", b""),
            ("blank_lines.txt", b"\n\nhello world\n"),
            ("p_word.txt", b"Python 3.12\n"),
        ];
        for (name, bytes) in samples {
            assert!(
                !matches_magic_bytes(bytes),
                "{name} should not match magic bytes"
            );
            assert!(
                !has_media_extension(Path::new(name)),
                "{name} should not match media extensions"
            );
        }
    }

    #[test]
    fn detects_renamed_media_with_magic_bytes_only() {
        let dir = tempfile::tempdir().unwrap();
        let renamed_jpg = dir.path().join("photo.py");
        let renamed_mp4 = dir.path().join("clip");
        fs::copy(crate::test_image("common/sample.jpg"), &renamed_jpg).unwrap();
        fs::copy(crate::test_image("video/sample.mp4"), &renamed_mp4).unwrap();

        assert!(matches_file(&renamed_jpg, ScanFilter::MagicBytes).unwrap());
        assert!(!matches_file(&renamed_jpg, ScanFilter::Extension).unwrap());
        assert!(matches_file(&renamed_mp4, ScanFilter::MagicBytes).unwrap());
        assert!(!matches_file(&renamed_mp4, ScanFilter::Extension).unwrap());
    }

    #[test]
    fn matches_all_tagged_and_supported_test_fixtures() {
        let root = crate::test_image("tagged");
        let reference: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("reference.json")).unwrap()).unwrap();
        for name in reference.as_object().unwrap().keys() {
            let path = root.join(name);
            let ext = path.extension().and_then(OsStr::to_str).unwrap_or_default();
            // PDF and EPS in test_images/tagged are application/* documents, not image/video media.
            if matches!(ext, "pdf" | "eps") {
                continue;
            }
            assert!(
                matches_file(&path, ScanFilter::MagicBytes).unwrap(),
                "MagicBytes missed tagged fixture {name}"
            );
            assert!(
                matches_file(&path, ScanFilter::Extension).unwrap(),
                "Extension missed tagged fixture {name}"
            );
        }
        // Also verify PICT (512-byte preamble) and JBIG in legacy fixtures.
        for rel in [
            "legacy/sample.pict",
            "legacy/sample.jbig",
            "editor/sample.tga",
            "hdr-pro/sample.exr",
            "hdr-pro/sample.hdr",
            "web/sample.svg",
            "icon/favicon.ico",
            "icon/sample.cur",
        ] {
            let path = crate::test_image(rel);
            assert!(
                matches_file(&path, ScanFilter::MagicBytes).unwrap(),
                "MagicBytes missed {rel}"
            );
            assert!(
                matches_file(&path, ScanFilter::Extension).unwrap(),
                "Extension missed {rel}"
            );
        }
    }

    #[test]
    fn excludes_vcs_and_macos_metadata_entries() {
        assert!(is_excluded_entry_name(OsStr::new(".git"), true));
        assert!(is_excluded_entry_name(OsStr::new(".Spotlight-V100"), true));
        assert!(is_excluded_entry_name(OsStr::new("node_modules"), true));
        assert!(!is_excluded_entry_name(OsStr::new("Photos"), true));
        assert!(is_excluded_entry_name(OsStr::new(".DS_Store"), false));
        assert!(is_excluded_entry_name(OsStr::new("._IMG_0001.JPG"), false));
        assert!(!is_excluded_entry_name(OsStr::new("IMG_0001.JPG"), false));
    }
}
