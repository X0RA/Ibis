# Image Format Test Fixtures

This directory holds a small, reproducible set of media files for testing format detection, decoding, and metadata reading across ibis.

Generated images are tiny (`64×64`, using the same gradient, circle, and white square pattern) so decoder differences show up clearly. Camera RAW samples are real captures from [raw.pixls.us](https://raw.pixls.us/) under CC0 / public domain.

## Directory layout

### `common/`
| File | Notes |
|---|---|
| `sample.jpg` | Baseline JPEG |
| `sample_progressive.jpg` | Progressive JPEG |
| `sample.png` | PNG with alpha |
| `sample.gif` | Single-frame GIF with 1-bit transparency |
| `sample_animated.gif` | 8-frame looping GIF |
| `sample.bmp` | Windows BMP |
| `sample.tiff` | LZW TIFF with alpha |
| `sample.tif` | Deflate TIFF (`.tif` extension) |

### `web/`
| File | Notes |
|---|---|
| `sample.webp` / `sample_lossless.webp` | Lossy and lossless WebP with alpha |
| `sample_animated.webp` | 8-frame animated WebP |
| `sample.avif` / `sample_animated.avif` | Still and animated AVIF |
| `sample_animated.apng` | Animated PNG |
| `sample.jxl` / `sample_lossless.jxl` | Lossy and lossless JPEG XL with alpha |
| `sample.heic` | HEIF/HEIC (HEVC) |
| `sample.svg` / `sample.svgz` | Plain and gzipped SVG |
| `sample.qoi` | QOI (Quite OK Image) |

### `icon/`
| File | Notes |
|---|---|
| `favicon.ico` | Multi-size ICO (16, 32, 48) |
| `sample.cur` | Windows cursor |
| `sample.icns` | macOS icon (16, 32, 128 PNG entries) |

### `editor/`
| File | Notes |
|---|---|
| `sample.psd` | Flattened Photoshop document |
| `sample.tga` | Targa |
| `sample.sgi` | SGI / RGB |
| `sample.dds` | DirectDraw Surface |
| `sample.miff` | ImageMagick native format |
| `sample.pdf` / `sample.eps` | Raster wrapped in PDF / Encapsulated PostScript |

### `hdr-pro/`
| File | Notes |
|---|---|
| `sample.exr` | 32-bit float OpenEXR (ZIP, HDR values up to 4.0) |
| `sample.hdr` | Radiance RGBE |
| `sample.pfm` | Portable Float Map |
| `sample.dpx` | Digital Picture Exchange |
| `sample.jp2` / `sample.j2k` | JPEG 2000 (JP2 container and raw codestream) |
| `sample.jxr` | JPEG XR / HD Photo |
| `sample_16bit.tiff` | 16-bit-per-channel TIFF |

### `legacy/`
PCX, Netpbm (`ppm`, `pgm`, `pbm`, `pam`), X11 (`xbm`, `xpm`, `xwd`), Sun Raster (`ras`), `wbmp`, `jng`, `mng`, `fits`, classic Mac `pict`, and `jbig`.

### `raw/`
| File | Format | Camera |
|---|---|---|
| `Canon_EOS-40D.cr2` | CR2 (sRAW) | Canon EOS 40D |
| `Canon_EOS-R6.cr3` | CR3 | Canon EOS R6 |
| `Canon_PowerShot-G1.crw` | CRW (CIFF) | Canon PowerShot G1 |
| `Nikon_D2H.nef` | NEF | Nikon D2H |
| `Sony_ILCE-7S.arw` | ARW | Sony A7S |
| `Fujifilm_FinePix-S5000.raf` | RAF | Fujifilm FinePix S5000 |
| `Canon_EOS-5D-Mark-III.dng` | DNG | Canon 5D Mark III (Adobe-converted) |
| `Olympus_E-10.orf` | ORF | Olympus E-10 |
| `Panasonic_DMC-LX7.rw2` | RW2 | Panasonic LX7 |
| `Pentax_K10D.pef` | PEF | Pentax K10D |
| `Sigma_DP1.x3f` | X3F (Foveon) | Sigma DP1 |
| `Minolta_DiMAGE-5.mrw` | MRW | Minolta DiMAGE 5 |
| `GoPro_HERO7-Black.gpr` | GPR (DNG + VC-5) | GoPro HERO7 Black |

Notable RAW edge cases: `gpr` requires GoPro's SDK (stock LibRaw rejects it), `x3f` support has been dropped by several newer decoders, and the `cr2` sample is an sRAW variant that some decoders handle differently from full-size CR2.

### `video/`
`sample.mp4` is a 1-second `64×48` H.264 test clip used to verify content-based video detection (including when renamed with an image extension):

```sh
ffmpeg -f lavfi -i 'testsrc2=size=64x48:rate=6:duration=1' -c:v libx264 -pix_fmt yuv420p -movflags +faststart sample.mp4
```

### `tagged/`
Synthetic copies populated with broad EXIF, XMP, and IPTC tags for comparing metadata readers (`exiftool-rs`, ExifTool, and Exiv2). All GPS coordinates are synthetic and outside Australia; original fixtures remain untouched. See [tagged/support.md](tagged/support.md) for format coverage and [tagged/reference.json](tagged/reference.json) for the baseline tag output.

## How tests use this directory

Automated tests select specific supported fixtures from here — this is a broad format exploration set, not a claim that every file decodes in ibis. AVIF and JPEG XL colour/alpha checks compare against `common/sample.png`. The opt-in RAW smoke test and benchmark default to `raw/Nikon_D2H.nef`, and the JPEG benchmark defaults to `common/sample.jpg`. Tests that rename files, edit metadata, or adjust timestamps always work on temporary copies and never modify files in place.
