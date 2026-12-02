# Tagged Fixture Support

Generated with ExifTool 13.55 (**41** tagged fixtures, **26** skipped).

[reference.json](reference.json) contains the exact grouped tags and numeric values extracted by ExifTool from each file, serving as the baseline when testing `exiftool-rs` and fallback readers.

All metadata uses synthetic names, sanitized serial/image IDs, and GPS coordinates outside Australia. Dates, ratings, and other fields deliberately differ across metadata groups so priority and precedence rules can be tested. Original fixtures outside `tagged/` are untouched.

## Validation notes

- The write warnings listed below are expected minor warnings (non-standard IPTC chunks in PNG-family formats and lossless ISO BMFF wrapping of JPEG XL codestreams).
- Local ImageMagick decoding checks showed no regressions against the untagged originals: 38 files decoded cleanly, while `jxr`, `gpr`, and `x3f` failed for both original and tagged copies.

## Tagged fixtures

| File | Extracted fields | Write warnings |
|---|---:|---:|
| `common/sample.gif` | 37 | 0 |
| `common/sample.jpg` | 119 | 0 |
| `common/sample.png` | 110 | 1 |
| `common/sample.tif` | 113 | 0 |
| `common/sample.tiff` | 114 | 0 |
| `common/sample_animated.gif` | 39 | 0 |
| `common/sample_progressive.jpg` | 119 | 0 |
| `editor/sample.eps` | 106 | 0 |
| `editor/sample.pdf` | 35 | 0 |
| `editor/sample.psd` | 115 | 0 |
| `hdr-pro/sample.jp2` | 114 | 0 |
| `hdr-pro/sample.jxr` | 110 | 0 |
| `hdr-pro/sample_16bit.tiff` | 119 | 0 |
| `legacy/sample.jng` | 115 | 1 |
| `legacy/sample.mng` | 118 | 1 |
| `legacy/sample.pbm` | 8 | 0 |
| `legacy/sample.pgm` | 9 | 0 |
| `legacy/sample.ppm` | 9 | 0 |
| `raw/Canon_EOS-40D.cr2` | 368 | 0 |
| `raw/Canon_EOS-5D-Mark-III.dng` | 142 | 0 |
| `raw/Canon_EOS-R6.cr3` | 589 | 0 |
| `raw/Canon_PowerShot-G1.crw` | 145 | 0 |
| `raw/Fujifilm_FinePix-S5000.raf` | 180 | 0 |
| `raw/GoPro_HERO7-Black.gpr` | 165 | 0 |
| `raw/Minolta_DiMAGE-5.mrw` | 173 | 0 |
| `raw/Nikon_D2H.nef` | 229 | 0 |
| `raw/Olympus_E-10.orf` | 172 | 0 |
| `raw/Panasonic_DMC-LX7.rw2` | 326 | 0 |
| `raw/Pentax_K10D.pef` | 314 | 0 |
| `raw/Sigma_DP1.x3f` | 226 | 0 |
| `raw/Sony_ILCE-7S.arw` | 359 | 0 |
| `video/sample.mp4` | 93 | 0 |
| `web/sample.avif` | 113 | 0 |
| `web/sample.heic` | 121 | 0 |
| `web/sample.jxl` | 94 | 1 |
| `web/sample.webp` | 100 | 0 |
| `web/sample_animated.apng` | 112 | 1 |
| `web/sample_animated.avif` | 85 | 0 |
| `web/sample_animated.webp` | 95 | 0 |
| `web/sample_lossless.jxl` | 94 | 1 |
| `web/sample_lossless.webp` | 95 | 0 |

## Unwritable fixtures (skipped by ExifTool)

`common/sample.bmp`, `editor/sample.dds`, `editor/sample.miff`, `editor/sample.sgi`, `editor/sample.tga`, `hdr-pro/sample.dpx`, `hdr-pro/sample.exr`, `hdr-pro/sample.hdr`, `hdr-pro/sample.j2k` (raw J2C codestream), `hdr-pro/sample.pfm`, `icon/favicon.ico`, `icon/sample.cur`, `icon/sample.icns`, `legacy/sample.fits`, `legacy/sample.jbig`, `legacy/sample.pam`, `legacy/sample.pcx`, `legacy/sample.pict`, `legacy/sample.ras`, `legacy/sample.wbmp`, `legacy/sample.xbm`, `legacy/sample.xpm`, `legacy/sample.xwd`, `web/sample.qoi`, `web/sample.svg`, `web/sample.svgz`.
