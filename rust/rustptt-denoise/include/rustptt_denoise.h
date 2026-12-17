#ifndef RUSTPTT_DENOISE_H_
#define RUSTPTT_DENOISE_H_

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/**
 * Initializes the Rust DeepFilterNet3 server denoiser from environment variables:
 *   RUSTPTT_DENOISE_ENABLED (default: true)
 *   RUSTPTT_DENOISE_ATTEN_LIMIT_DB (default: 30.0)
 *   RUSTPTT_DENOISE_BITRATE (default: 32000)
 *   RUSTPTT_DENOISE_POST_FILTER (default: 0.0)
 * Returns 1 if enabled and ready, 0 if disabled or failed.
 */
int rustptt_denoise_init(void);

/**
 * Decodes an incoming 48 kHz Mumble Opus voice packet, runs DeepFilterNet3
 * neural noise suppression on 10 ms (480-sample) frames + clean speech leveling,
 * and re-encodes to Opus.
 *
 * Returns > 0: byte length written to out_opus.
 * Returns 0: passthrough (denoiser disabled, empty payload, or terminator-only).
 * Returns -2: drop duplicate/out-of-order stale frame (caller should not forward).
 * Returns -1: error (caller should passthrough original payload).
 * If the worker falls >100 ms behind real time, DeepFilterNet3 is skipped for the rest of the
 * utterance but packets are still re-encoded (return > 0).
 */
ptrdiff_t rustptt_denoise_opus_packet(
    uint32_t session_id,
    uint64_t frame_number,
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
