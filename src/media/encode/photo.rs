use super::{JpegSubsampling, PhotoConfig, PhotoFormat, ResizeMode};
use crate::media::{
    ImageEntry,
    decoder::{self, Cancellation, DecodeRequest},
};
use image::{DynamicImage, ImageEncoder, RgbaImage};
use std::{ffi::c_int, path::Path, ptr, time::Instant};

unsafe extern "C" {
    fn photo_jpeg_encode(
        rgb: *const u8,
        width: u32,
        height: u32,
        quality: c_int,
        subsampling: c_int,
        progressive: c_int,
        out_buf: *mut *mut u8,
        out_len: *mut usize,
    ) -> c_int;
    fn photo_jpeg_free(buf: *mut u8);

    fn photo_jxl_encode(
        pixels: *const u8,
        width: u32,
        height: u32,
        channels: u32,
        distance: f32,
        lossless: c_int,
        effort: c_int,
        max_threads: c_int,
        out_buf: *mut *mut u8,
        out_len: *mut usize,
    ) -> c_int;
    fn photo_jxl_transcode_jpeg(
        jpeg_bytes: *const u8,
        jpeg_len: usize,
        effort: c_int,
        store_metadata: c_int,
        max_threads: c_int,
        out_buf: *mut *mut u8,
        out_len: *mut usize,
    ) -> c_int;
    fn photo_jxl_free(buf: *mut u8);
}

#[derive(Clone, Debug)]
pub struct EncodedPhoto {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub lossless_jpeg_transcoded: bool,
    pub preserved_high_bit_depth: bool,
    pub resized: bool,
    pub elapsed_ms: u64,
}

/// Decodes a photo into full-resolution oriented 8-bit sRGB RGBA pixels,
/// optionally baking Ibis's local 90°-turn rotation.
pub fn decode_source_rgba(
    entry: &ImageEntry,
    local_rotation: i32,
    bake_rotation: bool,
    cancel: &Cancellation,
) -> Result<(RgbaImage, (u32, u32), String), String> {
    let decoded = decoder::decode(
        &DecodeRequest {
            path: &entry.path,
            format: &entry.format,
            orientation: entry.orientation,
            full: true,
            edge: 0,
        },
        cancel,
    )?;
    let mut img = DynamicImage::ImageRgba8(decoded.pixels);
    if bake_rotation {
        img = match local_rotation.rem_euclid(4) {
            1 => img.rotate90(),
            2 => img.rotate180(),
            3 => img.rotate270(),
            _ => img,
        };
    }
    let rgba = img.into_rgba8();
    let dims = (rgba.width(), rgba.height());
    Ok((rgba, dims, decoded.note))
}

/// Computes target dimensions under `ResizeMode`, never upscaling.
pub fn target_dimensions(width: u32, height: u32, config: &PhotoConfig) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (width, height);
    }
    match config.resize_mode {
        ResizeMode::None => (width, height),
        ResizeMode::MaxLongEdge => {
            let limit = config.resize_max_edge.max(16);
            let long = width.max(height);
            if long <= limit {
                return (width, height);
            }
            let scale = f64::from(limit) / f64::from(long);
            let nw = ((f64::from(width) * scale).round() as u32).max(1);
            let nh = ((f64::from(height) * scale).round() as u32).max(1);
            (nw, nh)
        }
        ResizeMode::Percent => {
            let pct = config.resize_percent.clamp(10, 100);
            if pct >= 100 {
                return (width, height);
            }
            let scale = f64::from(pct) / 100.0;
            let nw = ((f64::from(width) * scale).round() as u32).max(1);
            let nh = ((f64::from(height) * scale).round() as u32).max(1);
            (nw, nh)
        }
    }
}

thread_local! {
    static ENCODE_RESIZER: std::cell::RefCell<fast_image_resize::Resizer> =
        std::cell::RefCell::new(fast_image_resize::Resizer::new());
}

pub fn resize_rgba(img: &RgbaImage, target_w: u32, target_h: u32) -> Result<RgbaImage, String> {
    if (img.width(), img.height()) == (target_w, target_h) {
        return Ok(img.clone());
    }
    let src = fast_image_resize::images::ImageRef::new(
        img.width(),
        img.height(),
        img.as_raw(),
        fast_image_resize::PixelType::U8x4,
    )
    .map_err(|e| format!("Resize input failed: {e}"))?;
    let mut dst = fast_image_resize::images::Image::new(
        target_w,
        target_h,
        fast_image_resize::PixelType::U8x4,
    );
    let opts = fast_image_resize::ResizeOptions::new().resize_alg(
        fast_image_resize::ResizeAlg::Convolution(fast_image_resize::FilterType::Lanczos3),
    );
    ENCODE_RESIZER.with(|resizer| {
        resizer
            .borrow_mut()
            .resize(&src, &mut dst, &opts)
            .map_err(|e| format!("Resize failed: {e}"))
    })?;
    RgbaImage::from_raw(target_w, target_h, dst.into_vec())
        .ok_or_else(|| "Resize output buffer mismatch".into())
}

fn has_transparency(img: &RgbaImage) -> bool {
    img.as_raw()
        .as_chunks::<4>()
        .0
        .iter()
        .any(|px| px[3] != 255)
}

fn rgba_to_rgb_flat(img: &RgbaImage) -> Vec<u8> {
    let raw = img.as_raw();
    let mut rgb = Vec::with_capacity((raw.len() / 4) * 3);
    for px in raw.as_chunks::<4>().0 {
        if px[3] == 255 {
            rgb.extend_from_slice(&px[..3]);
        } else {
            // Composite transparent pixels cleanly onto white for formats without alpha (JPEG).
            let a = u16::from(px[3]);
            let inv = 255 - a;
            rgb.push(((u16::from(px[0]) * a + 255 * inv) / 255) as u8);
            rgb.push(((u16::from(px[1]) * a + 255 * inv) / 255) as u8);
            rgb.push(((u16::from(px[2]) * a + 255 * inv) / 255) as u8);
        }
    }
    rgb
}

/// Encodes already-decoded oriented sRGB RGBA pixels into target format bytes.
/// If `source_jpeg_path` is provided and `config` qualifies for lossless JPEG->JXL transcoding,
/// recompresses the original JPEG codestream bit-reversibly.
pub fn encode_rgba(
    rgba: &RgbaImage,
    config: &PhotoConfig,
    preserve_metadata: bool,
    source_jpeg_path: Option<&Path>,
    cancel: &Cancellation,
) -> Result<EncodedPhoto, String> {
    encode_rgba_with_threads(rgba, config, preserve_metadata, source_jpeg_path, 0, cancel)
}

pub fn encode_rgba_with_threads(
    rgba: &RgbaImage,
    config: &PhotoConfig,
    preserve_metadata: bool,
    source_jpeg_path: Option<&Path>,
    encode_threads: usize,
    cancel: &Cancellation,
) -> Result<EncodedPhoto, String> {
    cancel.check()?;
    let started = Instant::now();

    // Lossless JPEG->JXL requires preserving metadata (libjxl copies EXIF/XMP boxes from the
    // JPEG stream and does not physically rotate DCT blocks, so orientation must also be 1).
    if config.format == PhotoFormat::Jxl
        && config.jxl_lossless_jpeg
        && preserve_metadata
        && config.resize_mode == ResizeMode::None
        && let Some(jpeg_path) = source_jpeg_path
        && let Ok(jpeg_bytes) = std::fs::read(jpeg_path)
        && jpeg_bytes.starts_with(&[0xFF, 0xD8, 0xFF])
        && let Ok(jxl_bytes) = transcode_jpeg_to_jxl(
            &jpeg_bytes,
            config.effective_jxl_effort(),
            true,
            encode_threads,
        )
    {
        cancel.check()?;
        return Ok(EncodedPhoto {
            bytes: jxl_bytes,
            width: rgba.width(),
            height: rgba.height(),
            lossless_jpeg_transcoded: true,
            preserved_high_bit_depth: false,
            resized: false,
            elapsed_ms: started.elapsed().as_millis() as u64,
        });
    }

    let (tw, th) = target_dimensions(rgba.width(), rgba.height(), config);
    let resized = (tw, th) != (rgba.width(), rgba.height());
    let owned;
    let working = if resized {
        owned = resize_rgba(rgba, tw, th)?;
        &owned
    } else {
        rgba
    };
    cancel.check()?;

    let bytes = match config.format {
        PhotoFormat::Jpeg => encode_jpeg(working, config)?,
        PhotoFormat::Webp => encode_webp(working, config)?,
        PhotoFormat::Avif => encode_avif(working, config, encode_threads)?,
        PhotoFormat::Jxl => encode_jxl(working, config, encode_threads)?,
        PhotoFormat::Png => encode_png(working, config, preserve_metadata)?,
    };
    cancel.check()?;

    Ok(EncodedPhoto {
        bytes,
        width: working.width(),
        height: working.height(),
        lossless_jpeg_transcoded: false,
        preserved_high_bit_depth: false,
        resized,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// Encodes a 16-bit source (e.g. 16-bit TIFF or PNG) directly to a 16-bit lossless PNG,
/// preserving full 16-bit precision without truncating through Ibis's 8-bit preview decoder.
fn try_encode_high_bit_depth_png(
    entry: &ImageEntry,
    local_rotation: i32,
    config: &PhotoConfig,
    preserve_metadata: bool,
    cancel: &Cancellation,
) -> Option<Result<EncodedPhoto, String>> {
    if config.format != PhotoFormat::Png
        || config.resize_mode != ResizeMode::None
        || !super::is_high_bit_depth_photo(&entry.path, &entry.format)
    {
        return None;
    }
    let started = Instant::now();
    let reader = image::ImageReader::open(&entry.path)
        .ok()?
        .with_guessed_format()
        .ok()?;
    let mut img = match reader.decode() {
        Ok(i) => i,
        Err(e) => return Some(Err(format!("Could not decode 16-bit photo: {e}"))),
    };
    if !matches!(
        img,
        DynamicImage::ImageLuma16(_)
            | DynamicImage::ImageLumaA16(_)
            | DynamicImage::ImageRgb16(_)
            | DynamicImage::ImageRgba16(_)
    ) {
        return None;
    }
    if cancel.check().is_err() {
        return Some(Err("Cancelled".into()));
    }
    img = match entry.orientation {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img,
    };
    if config.bake_rotation {
        img = match local_rotation.rem_euclid(4) {
            1 => img.rotate90(),
            2 => img.rotate180(),
            3 => img.rotate270(),
            _ => img,
        };
    }
    let rgba16 = img.to_rgba16();
    let (w, h) = (rgba16.width(), rgba16.height());
    let has_alpha = rgba16
        .as_raw()
        .as_chunks::<4>()
        .0
        .iter()
        .any(|px| px[3] != u16::MAX);

    let mut raw_png = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new_with_quality(
        &mut raw_png,
        image::codecs::png::CompressionType::Fast,
        image::codecs::png::FilterType::Adaptive,
    );
    let write_res = if has_alpha {
        let mut be = Vec::with_capacity(rgba16.as_raw().len() * 2);
        for &sample in rgba16.as_raw() {
            be.extend_from_slice(&sample.to_be_bytes());
        }
        encoder.write_image(&be, w, h, image::ExtendedColorType::Rgba16)
    } else {
        let mut be = Vec::with_capacity((rgba16.as_raw().len() / 4) * 6);
        for px in rgba16.as_raw().as_chunks::<4>().0 {
            be.extend_from_slice(&px[0].to_be_bytes());
            be.extend_from_slice(&px[1].to_be_bytes());
            be.extend_from_slice(&px[2].to_be_bytes());
        }
        encoder.write_image(&be, w, h, image::ExtendedColorType::Rgb16)
    };
    if let Err(e) = write_res {
        return Some(Err(format!("16-bit PNG encoding failed: {e}")));
    }
    if cancel.check().is_err() {
        return Some(Err("Cancelled".into()));
    }
    let level = config.effective_png_level();
    let bytes = if level == 0 {
        raw_png
    } else {
        let mut opts = oxipng::Options::from_preset(level);
        // Never allow oxipng to silently reduce 16-bit depth down to 8-bit.
        opts.bit_depth_reduction = false;
        opts.color_type_reduction = false;
        opts.strip = if preserve_metadata {
            oxipng::StripChunks::None
        } else {
            oxipng::StripChunks::Safe
        };
        match oxipng::optimize_from_memory(&raw_png, &opts) {
            Ok(opt) => opt,
            Err(e) => return Some(Err(format!("16-bit PNG optimization failed: {e}"))),
        }
    };
    Some(Ok(EncodedPhoto {
        bytes,
        width: w,
        height: h,
        lossless_jpeg_transcoded: false,
        preserved_high_bit_depth: true,
        resized: false,
        elapsed_ms: started.elapsed().as_millis() as u64,
    }))
}

/// Full source-to-bytes encode helper for tests and single-threaded callers.
#[cfg(test)]
pub fn encode_entry(
    entry: &ImageEntry,
    local_rotation: i32,
    config: &PhotoConfig,
    preserve_metadata: bool,
    cancel: &Cancellation,
) -> Result<EncodedPhoto, String> {
    encode_entry_with_threads(entry, local_rotation, config, preserve_metadata, 0, cancel)
}

pub fn encode_entry_with_threads(
    entry: &ImageEntry,
    local_rotation: i32,
    config: &PhotoConfig,
    preserve_metadata: bool,
    encode_threads: usize,
    cancel: &Cancellation,
) -> Result<EncodedPhoto, String> {
    let can_transcode_jpeg = entry.format.eq_ignore_ascii_case("JPEG")
        && entry.orientation <= 1
        && preserve_metadata
        && (!config.bake_rotation || local_rotation.rem_euclid(4) == 0);
    if config.format == PhotoFormat::Jxl
        && config.jxl_lossless_jpeg
        && config.resize_mode == ResizeMode::None
        && can_transcode_jpeg
        && let Ok(jpeg_bytes) = std::fs::read(&entry.path)
        && jpeg_bytes.starts_with(&[0xFF, 0xD8, 0xFF])
    {
        let started = Instant::now();
        if let Ok(jxl_bytes) = transcode_jpeg_to_jxl(
            &jpeg_bytes,
            config.effective_jxl_effort(),
            true,
            encode_threads,
        ) {
            cancel.check()?;
            let (w, h) = image::ImageReader::with_format(
                std::io::Cursor::new(&jpeg_bytes),
                image::ImageFormat::Jpeg,
            )
            .into_dimensions()
            .unwrap_or_else(|_| {
                entry
                    .metadata
                    .get("ImageWidth")
                    .and_then(|v| v.as_u64())
                    .zip(entry.metadata.get("ImageHeight").and_then(|v| v.as_u64()))
                    .map(|(w, h)| (w as u32, h as u32))
                    .unwrap_or((0, 0))
            });
            return Ok(EncodedPhoto {
                bytes: jxl_bytes,
                width: w,
                height: h,
                lossless_jpeg_transcoded: true,
                preserved_high_bit_depth: false,
                resized: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
            });
        }
    }

    if let Some(res) =
        try_encode_high_bit_depth_png(entry, local_rotation, config, preserve_metadata, cancel)
    {
        return res;
    }

    let (rgba, _, _) = decode_source_rgba(entry, local_rotation, config.bake_rotation, cancel)?;
    // Do not retry JPEG transcoding inside `encode_rgba` if it was already attempted above.
    encode_rgba_with_threads(
        &rgba,
        config,
        preserve_metadata,
        None,
        encode_threads,
        cancel,
    )
}

fn encode_jpeg(img: &RgbaImage, config: &PhotoConfig) -> Result<Vec<u8>, String> {
    let rgb = rgba_to_rgb_flat(img);
    let subsampling = match config.jpeg_subsampling {
        JpegSubsampling::S420 => 0,
        JpegSubsampling::S422 => 1,
        JpegSubsampling::S444 => 2,
    };
    let mut out_ptr: *mut u8 = ptr::null_mut();
    let mut out_len: usize = 0;
    let rc = unsafe {
        photo_jpeg_encode(
            rgb.as_ptr(),
            img.width(),
            img.height(),
            c_int::from(config.quality.clamp(1, 100)),
            subsampling,
            c_int::from(config.jpeg_progressive),
            &mut out_ptr,
            &mut out_len,
        )
    };
    if rc != 0 || out_ptr.is_null() || out_len == 0 {
        return Err("TurboJPEG encoding failed".into());
    }
    let slice = unsafe { std::slice::from_raw_parts(out_ptr, out_len) };
    let result = slice.to_vec();
    unsafe { photo_jpeg_free(out_ptr) };
    Ok(result)
}

fn encode_webp(img: &RgbaImage, config: &PhotoConfig) -> Result<Vec<u8>, String> {
    let alpha = has_transparency(img);
    let rgb_buf;
    let encoder = if alpha {
        webp::Encoder::from_rgba(img.as_raw(), img.width(), img.height())
    } else {
        rgb_buf = rgba_to_rgb_flat(img);
        webp::Encoder::from_rgb(&rgb_buf, img.width(), img.height())
    };
    let mut cfg = webp::WebPConfig::new().map_err(|_| "Could not initialize WebP encoder")?;
    cfg.quality = f32::from(config.quality.clamp(1, 100));
    cfg.lossless = i32::from(config.lossless);
    cfg.method = i32::from(config.effective_webp_method());
    cfg.use_sharp_yuv = i32::from(config.webp_sharp_yuv && !config.lossless);
    cfg.alpha_quality = if config.lossless { 100 } else { 95 };
    cfg.thread_level = 1;
    let mem = encoder
        .encode_advanced(&cfg)
        .map_err(|e| format!("WebP encoding failed: {e:?}"))?;
    Ok(mem.to_vec())
}

fn encode_avif(
    img: &RgbaImage,
    config: &PhotoConfig,
    encode_threads: usize,
) -> Result<Vec<u8>, String> {
    let w = img.width() as usize;
    let h = img.height() as usize;
    let alpha = has_transparency(img);
    let quality = f32::from(config.quality.clamp(1, 100));
    let speed = config.effective_avif_speed();
    let mut encoder = ravif::Encoder::new()
        .with_quality(quality)
        .with_alpha_quality(quality.max(85.0))
        .with_speed(speed)
        .with_internal_color_model(ravif::ColorModel::YCbCr);
    if encode_threads > 0 {
        encoder = encoder.with_num_threads(Some(encode_threads));
    }

    let encoded = if alpha {
        let pixels: Vec<rgb::RGBA8> = img
            .as_raw()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| rgb::RGBA8::new(c[0], c[1], c[2], c[3]))
            .collect();
        encoder
            .encode_rgba(ravif::Img::new(pixels.as_slice(), w, h))
            .map_err(|e| format!("AVIF encoding failed: {e}"))?
    } else {
        let pixels: Vec<rgb::RGB8> = img
            .as_raw()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| rgb::RGB8::new(c[0], c[1], c[2]))
            .collect();
        encoder
            .encode_rgb(ravif::Img::new(pixels.as_slice(), w, h))
            .map_err(|e| format!("AVIF encoding failed: {e}"))?
    };
    Ok(encoded.avif_file)
}

fn encode_jxl(
    img: &RgbaImage,
    config: &PhotoConfig,
    encode_threads: usize,
) -> Result<Vec<u8>, String> {
    let alpha = has_transparency(img);
    let rgb_buf;
    let (ptr_in, channels) = if alpha {
        (img.as_raw().as_ptr(), 4u32)
    } else {
        rgb_buf = rgba_to_rgb_flat(img);
        (rgb_buf.as_ptr(), 3u32)
    };
    let mut out_ptr: *mut u8 = ptr::null_mut();
    let mut out_len: usize = 0;
    let rc = unsafe {
        photo_jxl_encode(
            ptr_in,
            img.width(),
            img.height(),
            channels,
            config.jxl_distance(),
            c_int::from(config.lossless),
            c_int::from(config.effective_jxl_effort()),
            c_int::try_from(encode_threads).unwrap_or(0),
            &mut out_ptr,
            &mut out_len,
        )
    };
    if rc != 0 || out_ptr.is_null() || out_len == 0 {
        return Err("JPEG XL encoding failed".into());
    }
    let slice = unsafe { std::slice::from_raw_parts(out_ptr, out_len) };
    let result = slice.to_vec();
    unsafe { photo_jxl_free(out_ptr) };
    Ok(result)
}

fn transcode_jpeg_to_jxl(
    jpeg_bytes: &[u8],
    effort: u8,
    store_metadata: bool,
    encode_threads: usize,
) -> Result<Vec<u8>, String> {
    let mut out_ptr: *mut u8 = ptr::null_mut();
    let mut out_len: usize = 0;
    let rc = unsafe {
        photo_jxl_transcode_jpeg(
            jpeg_bytes.as_ptr(),
            jpeg_bytes.len(),
            c_int::from(effort),
            c_int::from(store_metadata),
            c_int::try_from(encode_threads).unwrap_or(0),
            &mut out_ptr,
            &mut out_len,
        )
    };
    if rc != 0 || out_ptr.is_null() || out_len == 0 {
        return Err("JPEG XL lossless JPEG recompression failed".into());
    }
    let slice = unsafe { std::slice::from_raw_parts(out_ptr, out_len) };
    let result = slice.to_vec();
    unsafe { photo_jxl_free(out_ptr) };
    Ok(result)
}

fn encode_png(
    img: &RgbaImage,
    config: &PhotoConfig,
    preserve_metadata: bool,
) -> Result<Vec<u8>, String> {
    let alpha = has_transparency(img);
    let mut raw_png = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new_with_quality(
        &mut raw_png,
        image::codecs::png::CompressionType::Fast,
        image::codecs::png::FilterType::Adaptive,
    );
    if alpha {
        encoder
            .write_image(
                img.as_raw(),
                img.width(),
                img.height(),
                image::ExtendedColorType::Rgba8,
            )
            .map_err(|e| format!("PNG encoding failed: {e}"))?;
    } else {
        let rgb = rgba_to_rgb_flat(img);
        encoder
            .write_image(
                &rgb,
                img.width(),
                img.height(),
                image::ExtendedColorType::Rgb8,
            )
            .map_err(|e| format!("PNG encoding failed: {e}"))?;
    }

    let level = config.effective_png_level();
    if level == 0 {
        return Ok(raw_png);
    }
    let mut opts = oxipng::Options::from_preset(level);
    opts.strip = if preserve_metadata {
        oxipng::StripChunks::None
    } else {
        oxipng::StripChunks::Safe
    };
    oxipng::optimize_from_memory(&raw_png, &opts)
        .map_err(|e| format!("PNG optimization failed: {e}"))
}

/// Decodes encoded bytes back into RGBA pixels for true round-trip side-by-side preview.
pub fn decode_encoded_bytes(
    bytes: &[u8],
    format: PhotoFormat,
    cancel: &Cancellation,
) -> Result<RgbaImage, String> {
    let tmp = tempfile::Builder::new()
        .prefix("ibis-preview-")
        .suffix(&format!(".{}", format.extension()))
        .tempfile()
        .map_err(|e| format!("Could not create preview temp file: {e}"))?;
    std::fs::write(tmp.path(), bytes).map_err(|e| e.to_string())?;
    let decoded = decoder::decode(
        &DecodeRequest {
            path: tmp.path(),
            format: format.canonical_format(),
            orientation: 1,
            full: true,
            edge: 0,
        },
        cancel,
    )?;
    Ok(decoded.pixels)
}

unsafe extern "C" {
    fn photo_jxl_probe_info(
        bytes: *const u8,
        length: usize,
        out_width: *mut u32,
        out_height: *mut u32,
    ) -> i32;
}

/// Fast header/dimension verification for non-destructive `SaveToFolder` outputs,
/// avoiding a full-resolution re-decode of AVIF/JXL/PNG/WebP on every converted file
/// while still validating container integrity and output dimensions.
pub fn verify_encoded_photo_fast(
    path: &Path,
    format: PhotoFormat,
    expected_dims: Option<(u32, u32)>,
) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("Output file missing: {e}"))?;
    if meta.len() == 0 {
        return Err("Output photo is empty (0 bytes)".into());
    }
    let dims = match format {
        PhotoFormat::Jpeg | PhotoFormat::Png | PhotoFormat::Webp => {
            let reader = image::ImageReader::open(path)
                .map_err(|e| format!("Output verification failed: {e}"))?
                .with_guessed_format()
                .map_err(|e| format!("Output verification failed: {e}"))?;
            reader
                .into_dimensions()
                .map_err(|e| format!("Output verification failed: {e}"))?
        }
        PhotoFormat::Avif => {
            #[cfg(windows)]
            let _ = crate::runtime::heif()?;
            let bytes =
                std::fs::read(path).map_err(|e| format!("Output verification failed: {e}"))?;
            let ctx = libheif_rs::HeifContext::read_from_bytes(&bytes)
                .map_err(|e| format!("Output AVIF container invalid: {e}"))?;
            let handle = ctx
                .primary_image_handle()
                .map_err(|e| format!("Output AVIF primary image invalid: {e}"))?;
            (handle.width(), handle.height())
        }
        PhotoFormat::Jxl => {
            let bytes =
                std::fs::read(path).map_err(|e| format!("Output verification failed: {e}"))?;
            let (mut w, mut h) = (0u32, 0u32);
            let rc = unsafe { photo_jxl_probe_info(bytes.as_ptr(), bytes.len(), &mut w, &mut h) };
            if rc != 0 {
                return Err("Output JXL header verification failed".into());
            }
            (w, h)
        }
    };
    if dims.0 == 0 || dims.1 == 0 {
        return Err("Output photo reported zero dimensions".into());
    }
    if let Some((ew, eh)) = expected_dims
        && ew > 0
        && eh > 0
        && dims != (ew, eh)
        && dims != (eh, ew)
    {
        return Err(format!(
            "Output dimensions {}x{} do not match expected {}x{}",
            dims.0, dims.1, ew, eh
        ));
    }
    Ok(())
}

/// Post-write verification: reopens and decodes the finished photo *after* metadata
/// preservation to confirm it is intact and matches expected dimensions before any
/// in-place replacement can touch the original.
pub fn verify_encoded_photo(
    path: &Path,
    format: PhotoFormat,
    expected_dims: Option<(u32, u32)>,
) -> Result<(), String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("Output file missing: {e}"))?;
    if meta.len() == 0 {
        return Err("Output photo is empty (0 bytes)".into());
    }
    let cancel = Cancellation {
        generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        id: 0,
    };
    let decoded = decoder::decode(
        &DecodeRequest {
            path,
            format: format.canonical_format(),
            orientation: 1,
            full: false,
            edge: 256,
        },
        &cancel,
    )
    .map_err(|e| format!("Output verification failed: {e}"))?;
    if decoded.original.0 == 0 || decoded.original.1 == 0 {
        return Err("Output photo reported zero dimensions".into());
    }
    if let Some((ew, eh)) = expected_dims
        && ew > 0
        && eh > 0
        && decoded.original != (ew, eh)
        && decoded.original != (eh, ew)
    {
        return Err(format!(
            "Output dimensions {}x{} do not match expected {}x{}",
            decoded.original.0, decoded.original.1, ew, eh
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cancel() -> Cancellation {
        Cancellation {
            generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            id: 0,
        }
    }

    fn gradient_image(w: u32, h: u32, with_alpha: bool) -> RgbaImage {
        let mut img = RgbaImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let r = ((x * 255) / w.max(1)) as u8;
                let g = ((y * 255) / h.max(1)) as u8;
                let b = (((x + y) * 127) / (w + h).max(1)) as u8;
                let a = if with_alpha && x < w / 4 { 128 } else { 255 };
                img.put_pixel(x, y, image::Rgba([r, g, b, a]));
            }
        }
        img
    }

    #[test]
    fn encodes_and_verifies_all_five_photo_formats() {
        let img = gradient_image(64, 48, false);
        let cancel = test_cancel();
        let dir = tempfile::tempdir().unwrap();

        for format in [
            PhotoFormat::Jpeg,
            PhotoFormat::Webp,
            PhotoFormat::Avif,
            PhotoFormat::Jxl,
            PhotoFormat::Png,
        ] {
            let cfg = PhotoConfig {
                format,
                quality: 80,
                speed: super::super::SpeedPreset::Fast,
                ..PhotoConfig::default()
            };
            let encoded = encode_rgba(&img, &cfg, false, None, &cancel)
                .unwrap_or_else(|e| panic!("encode {format:?} failed: {e}"));
            assert!(
                !encoded.bytes.is_empty(),
                "{format:?} produced empty output"
            );
            assert_eq!((encoded.width, encoded.height), (64, 48));

            let out_path = dir.path().join(format!("out.{}", format.extension()));
            std::fs::write(&out_path, &encoded.bytes).unwrap();
            verify_encoded_photo(&out_path, format, Some((64, 48)))
                .unwrap_or_else(|e| panic!("verify {format:?} failed: {e}"));
        }
    }

    #[test]
    fn jpeg_to_jxl_lossless_recompression_works_on_sample() {
        let sample = crate::test_image("common/sample.jpg");
        let bytes = std::fs::read(&sample).unwrap();
        let jxl = transcode_jpeg_to_jxl(&bytes, 4, true, 0).unwrap();
        assert!(!jxl.is_empty());
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("recompressed.jxl");
        std::fs::write(&out, &jxl).unwrap();
        verify_encoded_photo(&out, PhotoFormat::Jxl, None).unwrap();
    }

    #[test]
    fn resize_never_upscales() {
        let cfg = PhotoConfig {
            resize_mode: ResizeMode::MaxLongEdge,
            resize_max_edge: 4000,
            ..PhotoConfig::default()
        };
        assert_eq!(target_dimensions(1920, 1080, &cfg), (1920, 1080));

        let cfg_down = PhotoConfig {
            resize_mode: ResizeMode::MaxLongEdge,
            resize_max_edge: 1000,
            ..PhotoConfig::default()
        };
        assert_eq!(target_dimensions(2000, 1000, &cfg_down), (1000, 500));
    }

    #[test]
    fn lossless_png_preserves_16bit_tiff_and_apng_is_guarded() {
        let tiff_16 = crate::test_image("tagged/hdr-pro/sample_16bit.tiff");
        if tiff_16.is_file() {
            let entry =
                crate::media::inspect_file(&tiff_16, crate::media::ExifDecoder::Auto, false);
            let cfg = PhotoConfig {
                format: PhotoFormat::Png,
                speed: super::super::SpeedPreset::Fast,
                ..PhotoConfig::default()
            };
            let cancel = Cancellation {
                generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                id: 0,
            };
            let encoded = encode_entry(&entry, 0, &cfg, true, &cancel).unwrap();
            assert!(
                encoded.preserved_high_bit_depth,
                "16-bit TIFF to PNG must preserve 16-bit depth"
            );
            let decoded = image::ImageReader::with_format(
                std::io::Cursor::new(&encoded.bytes),
                image::ImageFormat::Png,
            )
            .decode()
            .unwrap();
            assert!(
                matches!(
                    decoded,
                    DynamicImage::ImageRgb16(_) | DynamicImage::ImageRgba16(_)
                ),
                "expected 16-bit PNG output, got {:?}",
                decoded.color()
            );
        }

        let apng = crate::test_image("tagged/web/sample_animated.apng");
        if apng.is_file() {
            let entry = crate::media::inspect_file(&apng, crate::media::ExifDecoder::Auto, false);
            assert!(
                super::super::unsupported_photo_reason(&entry).is_some(),
                "APNG fixture must be rejected by unsupported_photo_reason (format={})",
                entry.format
            );
        }
    }
}
