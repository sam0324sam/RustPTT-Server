#ifndef RUSTPTT_DENOISE_H_
#define RUSTPTT_DENOISE_H_

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/**
 * Initializes the Rust DPDFNet server denoiser from environment variables:
 *   RUSTPTT_DENOISE_ENABLED (default: true)
 *   RUSTPTT_DENOISE_BITRATE (default: 32000)
 * Returns 1 if enabled and ready, 0 if disabled or failed.
 */
int rustptt_denoise_init(void);

/**
 * Decodes an incoming Mumble Opus voice packet at 16 kHz, runs DPDFNet neural
 * noise suppression on 10 ms (160-sample) frames + clean speech leveling,
 * and re-encodes to (wideband) Opus.
 *
 * Returns > 0: byte length written to out_opus.
 * Returns 0: passthrough (denoiser disabled, empty payload, or terminator-only).
 * Returns -2: drop duplicate/out-of-order stale frame (caller should not forward).
 * Returns -1: error (caller should passthrough original payload).
 * If the worker falls >100 ms behind real time, DPDFNet is skipped for the rest of the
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
 * Releases per-session DPDFNet and Opus codec state when a user disconnects.
 */
void rustptt_denoise_remove_session(uint32_t session_id);

#ifdef __cplusplus
}
#endif

#endif // RUSTPTT_DENOISE_H_
