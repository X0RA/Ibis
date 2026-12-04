#include <jxl/decode.h>
#include <jxl/encode.h>
#include <jxl/resizable_parallel_runner.h>
#if defined(__has_include)
#if __has_include(<jxl/version.h>)
#include <jxl/version.h>
#endif
#endif
#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <cstring>

#if defined(JPEGXL_NUMERIC_VERSION) && defined(JPEGXL_COMPUTE_NUMERIC_VERSION) && \
    JPEGXL_NUMERIC_VERSION >= JPEGXL_COMPUTE_NUMERIC_VERSION(0, 9, 0)
#define IBIS_JXL_ICC_NO_PIXEL_FORMAT 1
#else
#define IBIS_JXL_ICC_NO_PIXEL_FORMAT 0
#endif

namespace {

int drain_encoder(JxlEncoder *enc, unsigned char **out_buf, size_t *out_len) {
    size_t capacity = 64 * 1024;
    unsigned char *buf = static_cast<unsigned char *>(std::malloc(capacity));
    if (!buf) return -1;
    size_t offset = 0;
    for (;;) {
        // libjxl requires at least 32 bytes of available output space per call.
        if (capacity - offset < 32) {
            if (capacity > (SIZE_MAX / 2)) {
                std::free(buf);
                return -1;
            }
            size_t next_cap = capacity * 2;
            unsigned char *grown = static_cast<unsigned char *>(std::realloc(buf, next_cap));
            if (!grown) {
                std::free(buf);
                return -1;
            }
            buf = grown;
            capacity = next_cap;
        }
        uint8_t *next_out = buf + offset;
        size_t avail_out = capacity - offset;
        JxlEncoderStatus status = JxlEncoderProcessOutput(enc, &next_out, &avail_out);
        offset = static_cast<size_t>(next_out - buf);
        if (status == JXL_ENC_SUCCESS) {
            break;
        }
        if (status != JXL_ENC_NEED_MORE_OUTPUT) {
            std::free(buf);
            return -1;
        }
    }
    if (offset == 0) {
        std::free(buf);
        return -1;
    }
    *out_buf = buf;
    *out_len = offset;
    return 0;
}

} // namespace

extern "C" {

// Encodes 8-bit RGB (channels=3) or RGBA (channels=4) sRGB pixels into a JXL
// ISOBMFF container (so EXIF/XMP boxes can be written cleanly by ExifTool).
int photo_jxl_encode(const unsigned char *pixels, unsigned width, unsigned height,
                     unsigned channels, float distance, int lossless, int effort,
                     int max_threads, unsigned char **out_buf, size_t *out_len) {
    if (!pixels || width == 0 || height == 0 || (channels != 3 && channels != 4) ||
        !out_buf || !out_len) {
        return -1;
    }

    JxlEncoder *enc = JxlEncoderCreate(nullptr);
    if (!enc) return -1;

    void *runner = JxlResizableParallelRunnerCreate(nullptr);
    if (runner) {
        uint32_t threads = JxlResizableParallelRunnerSuggestThreads(width, height);
        if (max_threads > 0 && static_cast<uint32_t>(max_threads) < threads) {
            threads = static_cast<uint32_t>(max_threads);
        }
        JxlResizableParallelRunnerSetThreads(runner, threads);
        if (JxlEncoderSetParallelRunner(enc, JxlResizableParallelRunner, runner) != JXL_ENC_SUCCESS) {
            JxlEncoderDestroy(enc);
            JxlResizableParallelRunnerDestroy(runner);
            return -1;
        }
    }

    int rc = -1;
    do {
        if (JxlEncoderUseContainer(enc, JXL_TRUE) != JXL_ENC_SUCCESS) break;

        JxlBasicInfo info;
        JxlEncoderInitBasicInfo(&info);
        info.xsize = width;
        info.ysize = height;
        info.bits_per_sample = 8;
        info.exponent_bits_per_sample = 0;
        info.num_color_channels = 3;
        info.num_extra_channels = (channels == 4) ? 1 : 0;
        info.alpha_bits = (channels == 4) ? 8 : 0;
        info.alpha_exponent_bits = 0;
        info.uses_original_profile = lossless ? JXL_TRUE : JXL_FALSE;

        if (JxlEncoderSetBasicInfo(enc, &info) != JXL_ENC_SUCCESS) break;

        JxlColorEncoding color_encoding = {};
        JxlColorEncodingSetToSRGB(&color_encoding, JXL_FALSE);
        if (JxlEncoderSetColorEncoding(enc, &color_encoding) != JXL_ENC_SUCCESS) break;

        JxlEncoderFrameSettings *opts = JxlEncoderFrameSettingsCreate(enc, nullptr);
        if (!opts) break;

        int clamped_effort = effort < 1 ? 1 : (effort > 9 ? 9 : effort);
        JxlEncoderFrameSettingsSetOption(opts, JXL_ENC_FRAME_SETTING_EFFORT, clamped_effort);

        if (lossless) {
            if (JxlEncoderSetFrameLossless(opts, JXL_TRUE) != JXL_ENC_SUCCESS) break;
        } else {
            float d = distance < 0.0f ? 0.0f : (distance > 15.0f ? 15.0f : distance);
            if (JxlEncoderSetFrameDistance(opts, d) != JXL_ENC_SUCCESS) break;
        }

        JxlPixelFormat format = {};
        format.num_channels = channels;
        format.data_type = JXL_TYPE_UINT8;
        format.endianness = JXL_NATIVE_ENDIAN;
        format.align = 0;

        size_t byte_size = static_cast<size_t>(width) * static_cast<size_t>(height) *
                           static_cast<size_t>(channels);
        if (JxlEncoderAddImageFrame(opts, &format, pixels, byte_size) != JXL_ENC_SUCCESS) break;

        JxlEncoderCloseInput(enc);
        rc = drain_encoder(enc, out_buf, out_len);
    } while (false);

    JxlEncoderDestroy(enc);
    if (runner) JxlResizableParallelRunnerDestroy(runner);
    return rc;
}

// Losslessly recompresses a JPEG codestream into a JXL container (bit-reversible
// when store_metadata is enabled). Preserves original JPEG metadata & ICC profile.
int photo_jxl_transcode_jpeg(const unsigned char *jpeg_bytes, size_t jpeg_len,
                             int effort, int store_metadata, int max_threads,
                             unsigned char **out_buf, size_t *out_len) {
    if (!jpeg_bytes || jpeg_len == 0 || !out_buf || !out_len) return -1;

    JxlEncoder *enc = JxlEncoderCreate(nullptr);
    if (!enc) return -1;

    void *runner = JxlResizableParallelRunnerCreate(nullptr);
    if (runner) {
        uint32_t threads = JxlResizableParallelRunnerSuggestThreads(2048, 2048);
        if (max_threads > 0 && static_cast<uint32_t>(max_threads) < threads) {
            threads = static_cast<uint32_t>(max_threads);
        }
        JxlResizableParallelRunnerSetThreads(runner, threads);
        if (JxlEncoderSetParallelRunner(enc, JxlResizableParallelRunner, runner) != JXL_ENC_SUCCESS) {
            JxlEncoderDestroy(enc);
            JxlResizableParallelRunnerDestroy(runner);
            return -1;
        }
    }

    int rc = -1;
    do {
        if (JxlEncoderUseContainer(enc, JXL_TRUE) != JXL_ENC_SUCCESS) break;
        if (store_metadata && JxlEncoderStoreJPEGMetadata(enc, JXL_TRUE) != JXL_ENC_SUCCESS) break;

        JxlEncoderFrameSettings *opts = JxlEncoderFrameSettingsCreate(enc, nullptr);
        if (!opts) break;

        int clamped_effort = effort < 1 ? 1 : (effort > 9 ? 9 : effort);
        JxlEncoderFrameSettingsSetOption(opts, JXL_ENC_FRAME_SETTING_EFFORT, clamped_effort);

        if (JxlEncoderAddJPEGFrame(opts, jpeg_bytes, jpeg_len) != JXL_ENC_SUCCESS) break;

        JxlEncoderCloseInput(enc);
        rc = drain_encoder(enc, out_buf, out_len);
    } while (false);

    JxlEncoderDestroy(enc);
    if (runner) JxlResizableParallelRunnerDestroy(runner);
    return rc;
}

// Multithreaded native libjxl decode into 8-bit RGBA with container orientation
// applied and optional embedded ICC profile extracted.
int photo_jxl_decode(const unsigned char *bytes, size_t length, uint64_t max_pixels,
                     unsigned *out_width, unsigned *out_height,
                     unsigned char **out_rgba, size_t *out_rgba_len,
                     unsigned char **out_icc, size_t *out_icc_len) {
    if (!bytes || length == 0 || !out_width || !out_height || !out_rgba || !out_rgba_len ||
        !out_icc || !out_icc_len) {
        return -1;
    }
    *out_rgba = nullptr;
    *out_rgba_len = 0;
    *out_icc = nullptr;
    *out_icc_len = 0;

    JxlDecoder *dec = JxlDecoderCreate(nullptr);
    if (!dec) return -1;
    void *runner = JxlResizableParallelRunnerCreate(nullptr);
    if (runner) {
        if (JxlDecoderSetParallelRunner(dec, JxlResizableParallelRunner, runner) != JXL_DEC_SUCCESS) {
            JxlDecoderDestroy(dec);
            JxlResizableParallelRunnerDestroy(runner);
            return -1;
        }
    }

    int rc = -1;
    unsigned char *rgba = nullptr;
    size_t rgba_len = 0;
    unsigned char *icc = nullptr;
    size_t icc_len = 0;
    unsigned w = 0, h = 0;

    do {
        if (JxlDecoderSubscribeEvents(
                dec, JXL_DEC_BASIC_INFO | JXL_DEC_COLOR_ENCODING | JXL_DEC_FULL_IMAGE) !=
            JXL_DEC_SUCCESS) {
            break;
        }
        if (JxlDecoderSetInput(dec, bytes, length) != JXL_DEC_SUCCESS) break;
        JxlDecoderCloseInput(dec);

        JxlPixelFormat format = {};
        format.num_channels = 4;
        format.data_type = JXL_TYPE_UINT8;
        format.endianness = JXL_NATIVE_ENDIAN;
        format.align = 0;

        bool got_image = false;
        for (;;) {
            JxlDecoderStatus status = JxlDecoderProcessInput(dec);
            if (status == JXL_DEC_BASIC_INFO) {
                JxlBasicInfo info;
                if (JxlDecoderGetBasicInfo(dec, &info) != JXL_DEC_SUCCESS) break;
                if (info.xsize == 0 || info.ysize == 0 ||
                    static_cast<uint64_t>(info.xsize) * static_cast<uint64_t>(info.ysize) >
                        max_pixels) {
                    break;
                }
                w = info.xsize;
                h = info.ysize;
                // libjxl applies orientation by default (keep_orientation=false), so
                // orientations 5-8 (transpose/rotate90/antitranspose/rotate270) swap dims.
                if (info.orientation >= JXL_ORIENT_TRANSPOSE) {
                    unsigned tmp = w;
                    w = h;
                    h = tmp;
                }
                if (runner) {
                    uint32_t threads = JxlResizableParallelRunnerSuggestThreads(w, h);
                    if (threads > 4) threads = 4;
                    JxlResizableParallelRunnerSetThreads(runner, threads);
                }
            } else if (status == JXL_DEC_COLOR_ENCODING) {
                if (icc) {
                    std::free(icc);
                    icc = nullptr;
                    icc_len = 0;
                }
                size_t profile_size = 0;
#if IBIS_JXL_ICC_NO_PIXEL_FORMAT
                JxlDecoderStatus icc_sz_status = JxlDecoderGetICCProfileSize(
                    dec, JXL_COLOR_PROFILE_TARGET_DATA, &profile_size);
#else
                JxlDecoderStatus icc_sz_status = JxlDecoderGetICCProfileSize(
                    dec, nullptr, JXL_COLOR_PROFILE_TARGET_DATA, &profile_size);
#endif
                if (icc_sz_status == JXL_DEC_SUCCESS &&
                    profile_size > 0 && profile_size <= 16 * 1024 * 1024) {
                    icc = static_cast<unsigned char *>(std::malloc(profile_size));
                    if (!icc) break;
#if IBIS_JXL_ICC_NO_PIXEL_FORMAT
                    JxlDecoderStatus icc_status = JxlDecoderGetColorAsICCProfile(
                        dec, JXL_COLOR_PROFILE_TARGET_DATA, icc, profile_size);
#else
                    JxlDecoderStatus icc_status = JxlDecoderGetColorAsICCProfile(
                        dec, nullptr, JXL_COLOR_PROFILE_TARGET_DATA, icc, profile_size);
#endif
                    if (icc_status != JXL_DEC_SUCCESS) {
                        std::free(icc);
                        icc = nullptr;
                    } else {
                        icc_len = profile_size;
                    }
                }
            } else if (status == JXL_DEC_NEED_IMAGE_OUT_BUFFER) {
                size_t buffer_size = 0;
                if (JxlDecoderImageOutBufferSize(dec, &format, &buffer_size) != JXL_DEC_SUCCESS) {
                    break;
                }
                size_t expected = static_cast<size_t>(w) * static_cast<size_t>(h) * 4;
                if (buffer_size != expected) break;
                rgba = static_cast<unsigned char *>(std::malloc(buffer_size));
                if (!rgba) break;
                rgba_len = buffer_size;
                if (JxlDecoderSetImageOutBuffer(dec, &format, rgba, buffer_size) !=
                    JXL_DEC_SUCCESS) {
                    break;
                }
            } else if (status == JXL_DEC_FULL_IMAGE) {
                got_image = true;
                break;
            } else if (status == JXL_DEC_SUCCESS) {
                break;
            } else {
                break;
            }
        }
        if (got_image && rgba && w > 0 && h > 0) {
            *out_width = w;
            *out_height = h;
            *out_rgba = rgba;
            *out_rgba_len = rgba_len;
            *out_icc = icc;
            *out_icc_len = icc_len;
            rgba = nullptr;
            icc = nullptr;
            rc = 0;
        }
    } while (false);

    if (rgba) std::free(rgba);
    if (icc) std::free(icc);
    JxlDecoderDestroy(dec);
    if (runner) JxlResizableParallelRunnerDestroy(runner);
    return rc;
}

// Fast header-only probe of upright JXL dimensions without decoding pixels.
int photo_jxl_probe_info(const unsigned char *bytes, size_t length,
                         unsigned *out_width, unsigned *out_height) {
    if (!bytes || length == 0 || !out_width || !out_height) return -1;
    JxlDecoder *dec = JxlDecoderCreate(nullptr);
    if (!dec) return -1;
    int rc = -1;
    do {
        if (JxlDecoderSubscribeEvents(dec, JXL_DEC_BASIC_INFO) != JXL_DEC_SUCCESS) break;
        if (JxlDecoderSetInput(dec, bytes, length) != JXL_DEC_SUCCESS) break;
        JxlDecoderCloseInput(dec);
        JxlDecoderStatus status = JxlDecoderProcessInput(dec);
        if (status == JXL_DEC_BASIC_INFO) {
            JxlBasicInfo info;
            if (JxlDecoderGetBasicInfo(dec, &info) == JXL_DEC_SUCCESS &&
                info.xsize > 0 && info.ysize > 0) {
                unsigned w = info.xsize;
                unsigned h = info.ysize;
                if (info.orientation >= JXL_ORIENT_TRANSPOSE) {
                    unsigned tmp = w;
                    w = h;
                    h = tmp;
                }
                *out_width = w;
                *out_height = h;
                rc = 0;
            }
        }
    } while (false);
    JxlDecoderDestroy(dec);
    return rc;
}

void photo_jxl_free(unsigned char *buf) {
    std::free(buf);
}

} // extern "C"
