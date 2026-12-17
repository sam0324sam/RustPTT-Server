#ifndef RUSTPTT_DENOISE_H_
#define RUSTPTT_DENOISE_H_

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/**
 * Initializes the Rust DeepFilterNet3-LL server denoiser from environment variables:
 *   RUSTPTT_DENOISE_ENABLED (default: true)
 *   RUSTPTT_DENOISE_ATTEN_LIMIT_DB (default: 60.0)
 *   RUSTPTT_DENOISE_BITRATE (default: 32000)
 *   RUSTPTT_DENOISE_POST_FILTER (default: 0.02)
 * Returns 1 if enabled and ready, 0 if disabled or failed.
 */
int rustptt_denoise_init(void);

/**
 * Decodes an incoming 48 kHz Mumble Opus voice packet, runs DeepFilterNet3-LL
 * neural noise suppression on 10 ms (480-sample) frames, and re-encodes to Opus.
 *
 * Returns > 0: byte length written to out_opus.
 * Returns 0: passthrough (denoiser disabled, empty payload, or terminator-only).
 * Returns < 0: error (caller should passthrough original payload).
 */
ptrdiff_t rustptt_denoise_opus_packet(
    uint32_t session_id,
    const uint8_t *in_opus,
    size_t in_len,
    bool is_terminator,
    uint8_t *out_opus,
    size_t out_cap
);

/**
 * Releases per-session DeepFilterNet3 and Opus codec state when a user disconnects.
 */
void rustptt_denoise_remove_session(uint32_t session_id);

#ifdef __cplusplus
}
#endif

#endif // RUSTPTT_DENOISE_H_
