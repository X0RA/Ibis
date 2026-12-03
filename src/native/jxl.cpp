#include <jxl/encode.h>
#include <jxl/resizable_parallel_runner.h>
#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <vector>

namespace {

int drain_encoder(JxlEncoder *enc, unsigned char **out_buf, size_t *out_len) {
    std::vector<uint8_t> compressed(64 * 1024);
    size_t offset = 0;
    for (;;) {
        if (offset == compressed.size()) {
            compressed.resize(compressed.size() * 2);
        }
        uint8_t *next_out = compressed.data() + offset;
        size_t avail_out = compressed.size() - offset;
        JxlEncoderStatus status = JxlEncoderProcessOutput(enc, &next_out, &avail_out);
        offset = static_cast<size_t>(next_out - compressed.data());
        if (status == JXL_ENC_SUCCESS) {
            break;
        }
        if (status != JXL_ENC_NEED_MORE_OUTPUT) {
            return -1;
        }
    }
    if (offset == 0) return -1;
    unsigned char *result = static_cast<unsigned char *>(std::malloc(offset));
    if (!result) return -1;
    std::memcpy(result, compressed.data(), offset);
    *out_buf = result;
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

void photo_jxl_free(unsigned char *buf) {
    std::free(buf);
}

} // extern "C"
