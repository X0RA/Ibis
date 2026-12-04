#include <turbojpeg.h>
#include <cstddef>
#include <cstdint>

// Use the stable TurboJPEG API, available on Linux, macOS and Windows.
extern "C" {
void *photo_jpeg_open(const unsigned char *bytes, size_t length, unsigned *width, unsigned *height) {
    tjhandle decoder = tjInitDecompress();
    if (!decoder) return nullptr;
    int w = 0, h = 0, sampling = 0, colorspace = 0;
    if (tjDecompressHeader3(decoder, bytes, static_cast<unsigned long>(length),
                            &w, &h, &sampling, &colorspace) != 0 || w <= 0 || h <= 0 ||
        colorspace == TJCS_CMYK || colorspace == TJCS_YCCK) {
        tjDestroy(decoder);
        return nullptr; // Retain the Rust decoder fallback for unusual JPEGs.
    }
    *width = static_cast<unsigned>(w);
    *height = static_cast<unsigned>(h);
    return decoder;
}
int photo_jpeg_read(void *decoder, const unsigned char *bytes, size_t length,
                    unsigned char *pixels, size_t capacity, unsigned width, unsigned height) {
    if (!decoder || !pixels || !width || !height ||
        uint64_t(width) * height * 3 != capacity) return -1;
    // Rust supplies exact 1, 1/2, 1/4 or 1/8 scaled dimensions. Accurate DCT
    // and normal chroma upsampling are retained, including in full-quality mode.
    return tjDecompress2(decoder, bytes, static_cast<unsigned long>(length), pixels,
                         static_cast<int>(width), 0, static_cast<int>(height), TJPF_RGB, 0);
}
int photo_jpeg_read_rgba(void *decoder, const unsigned char *bytes, size_t length,
                         unsigned char *pixels, size_t capacity, unsigned width, unsigned height) {
    if (!decoder || !pixels || !width || !height ||
        uint64_t(width) * height * 4 != capacity) return -1;
    return tjDecompress2(decoder, bytes, static_cast<unsigned long>(length), pixels,
                         static_cast<int>(width), 0, static_cast<int>(height), TJPF_RGBA, 0);
}
void photo_jpeg_close(void *decoder) { tjDestroy(decoder); }

// subsampling: 0 = 4:2:0, 1 = 4:2:2, 2 = 4:4:4
int photo_jpeg_encode(const unsigned char *rgb, unsigned width, unsigned height,
                      int quality, int subsampling, int progressive,
                      unsigned char **out_buf, size_t *out_len) {
    if (!rgb || width == 0 || height == 0 || !out_buf || !out_len) return -1;
    tjhandle enc = tjInitCompress();
    if (!enc) return -1;
    int samp = TJSAMP_420;
    if (subsampling == 1) samp = TJSAMP_422;
    else if (subsampling == 2) samp = TJSAMP_444;
    int flags = TJFLAG_ACCURATEDCT;
    if (progressive) flags |= TJFLAG_PROGRESSIVE;
    unsigned char *buf = nullptr;
    unsigned long size = 0;
    int rc = tjCompress2(enc, rgb, static_cast<int>(width), 0, static_cast<int>(height),
                         TJPF_RGB, &buf, &size, samp, quality, flags);
    tjDestroy(enc);
    if (rc != 0 || !buf || size == 0) {
        if (buf) tjFree(buf);
        return -1;
    }
    *out_buf = buf;
    *out_len = static_cast<size_t>(size);
    return 0;
}

int photo_jpeg_encode_rgba(const unsigned char *rgba, unsigned width, unsigned height,
                           int quality, unsigned char **out_buf, size_t *out_len) {
    if (!rgba || width == 0 || height == 0 || !out_buf || !out_len) return -1;
    tjhandle enc = tjInitCompress();
    if (!enc) return -1;
    unsigned char *buf = nullptr;
    unsigned long size = 0;
    int rc = tjCompress2(enc, rgba, static_cast<int>(width), 0, static_cast<int>(height),
                         TJPF_RGBA, &buf, &size, TJSAMP_420, quality, TJFLAG_FASTDCT);
    tjDestroy(enc);
    if (rc != 0 || !buf || size == 0) {
        if (buf) tjFree(buf);
        return -1;
    }
    *out_buf = buf;
    *out_len = static_cast<size_t>(size);
    return 0;
}

void photo_jpeg_free(unsigned char *buf) {
    if (buf) tjFree(buf);
}
}
