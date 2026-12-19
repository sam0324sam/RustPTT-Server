//! Server-side DPDFNet neural speech enhancement for RustPTT-Server.
//!
//! Per voice packet: Opus -> decode_float at 16 kHz -> DPDFNet baseline (10 ms / 160 samples,
//! see [`dpdfnet`]) -> leveler -> encode_float -> Opus (wideband). Opus decodes any stream at any
//! rate, so clients keep sending and receiving their usual 48 kHz Opus.
//!
//! Real-time guard: if a speaker's worker accumulates more than `PROCESSING_DEBT_BYPASS_US` of
//! processing debt (processing time beyond the audio duration, i.e. CPU starved), DPDFNet is
//! skipped for the rest of that utterance (still decoded/re-encoded through the same Opus
//! encoder) instead of letting the stream fall behind, stretch and reorder at the receivers.

use std::collections::HashMap;
use std::ffi::c_int;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

pub mod dpdfnet;

use dpdfnet::{Enhancer, Net};

const SAMPLE_RATE: c_int = dpdfnet::SAMPLE_RATE as c_int;
const HOP_SIZE: usize = dpdfnet::HOP; // 10 ms
const MAX_FRAME_SAMPLES: usize = dpdfnet::SAMPLE_RATE * 120 / 1000; // 120 ms max Opus packet
const OPUS_APPLICATION_VOIP: c_int = 2048;
const OPUS_SET_BITRATE_REQUEST: c_int = 4002;
const OPUS_SET_VBR_REQUEST: c_int = 4006;
const OPUS_SET_COMPLEXITY_REQUEST: c_int = 4010;
const OPUS_SET_INBAND_FEC_REQUEST: c_int = 4012;
const OPUS_SET_PACKET_LOSS_PERC_REQUEST: c_int = 4014;
const OPUS_SET_DTX_REQUEST: c_int = 4016;
const OPUS_SET_SIGNAL_REQUEST: c_int = 4024;
const OPUS_SIGNAL_VOICE: c_int = 3001;
const OPUS_RESET_STATE: c_int = 4028;
const MAX_SESSIONS: usize = 128;
const PREWARM_POOL_SIZE: usize = 4;
const MAX_POOL_SIZE: usize = 16;
const DUPLICATE_SEQ_WINDOW: u64 = 64;
const UTTERANCE_GAP_RESET_MS: u64 = 1_500;
const RESULT_DROP_DUPLICATE: isize = -2;
/// Any negative result other than -2 makes the C++ worker forward the original packet.
const RESULT_PASSTHROUGH: isize = -1;
/// Accumulated processing debt (worker slower than real time) that switches the rest of an
/// utterance to DPDFNet-less decode/encode. Network jitter cannot contribute to this debt.
const PROCESSING_DEBT_BYPASS_US: u64 = 100_000;
const FRAME_MS: u64 = 10;

#[repr(C)]
struct OpusDecoderRaw {
    _private: [u8; 0],
}

#[repr(C)]
struct OpusEncoderRaw {
    _private: [u8; 0],
}

// Windows (MSVC) links a static opus.lib (vcpkg x64-windows-static): the default dylib kind
// would reference __imp_opus_* import thunks, which a static library does not provide.
#[cfg_attr(windows, link(name = "opus", kind = "static"))]
#[cfg_attr(not(windows), link(name = "opus"))]
extern "C" {
    fn opus_decoder_create(fs: c_int, channels: c_int, error: *mut c_int) -> *mut OpusDecoderRaw;
    fn opus_decoder_destroy(st: *mut OpusDecoderRaw);
    fn opus_decoder_ctl(st: *mut OpusDecoderRaw, request: c_int, ...) -> c_int;
    fn opus_decode_float(
        st: *mut OpusDecoderRaw,
        data: *const u8,
        len: c_int,
        pcm: *mut f32,
        frame_size: c_int,
        decode_fec: c_int,
    ) -> c_int;

    fn opus_encoder_create(
        fs: c_int,
        channels: c_int,
        application: c_int,
        error: *mut c_int,
    ) -> *mut OpusEncoderRaw;
    fn opus_encoder_destroy(st: *mut OpusEncoderRaw);
    fn opus_encode_float(
        st: *mut OpusEncoderRaw,
        pcm: *const f32,
        frame_size: c_int,
        data: *mut u8,
        max_data_bytes: c_int,
    ) -> c_int;
    fn opus_encoder_ctl(st: *mut OpusEncoderRaw, request: c_int, ...) -> c_int;
}

/// Settings, read from `RUSTPTT_DENOISE_*` environment variables.
#[derive(Clone, Copy, Debug)]
pub struct DenoiseConfig {
    pub enabled: bool,
    pub bitrate: i32,
}

impl DenoiseConfig {
    pub fn from_env() -> Self {
        let enabled = std::env::var("RUSTPTT_DENOISE_ENABLED")
            .map(|v| !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
            .unwrap_or(true);
        let bitrate = std::env::var("RUSTPTT_DENOISE_BITRATE")
            .ok()
            .and_then(|v| v.parse::<i32>().ok())
            .map(|v| v.clamp(12_000, 96_000))
            .unwrap_or(32_000);
        Self { enabled, bitrate }
    }
}

/// Single clean post-DPDFNet speech-gated RMS leveler + soft peak limiter.
/// Runs AFTER neural noise suppression so silence/background noise is never pumped.
struct PostDenoiseLeveler {
    gain: f32,
}

impl PostDenoiseLeveler {
    const SPEECH_GATE_RMS: f32 = 0.0125; // ~ -38 dBFS
    const TARGET_RMS: f32 = 0.125; // ~ -18 dBFS
    const MIN_GAIN: f32 = 0.5;
    const MAX_GAIN: f32 = 2.8;
    const ALPHA_UP: f32 = 0.04;
    const ALPHA_DOWN: f32 = 0.15;
    const LIMIT_KNEE: f32 = 0.88;

    fn new() -> Self {
        Self { gain: 1.0 }
    }

    fn reset(&mut self) {
        self.gain = 1.0;
    }

    fn process_in_place(&mut self, samples: &mut [f32]) {
        if samples.is_empty() {
            return;
        }
        let sum_sq: f32 = samples.iter().map(|&s| s * s).sum();
        let rms = (sum_sq / samples.len() as f32).sqrt();
        if rms > Self::SPEECH_GATE_RMS {
            let desired = (Self::TARGET_RMS / rms).clamp(Self::MIN_GAIN, Self::MAX_GAIN);
            let alpha = if desired < self.gain {
                Self::ALPHA_DOWN
            } else {
                Self::ALPHA_UP
            };
            self.gain += (desired - self.gain) * alpha;
        }
        let g = self.gain;
        let headroom = 1.0 - Self::LIMIT_KNEE;
        for s in samples.iter_mut() {
            let x = *s * g;
            let ax = x.abs();
            *s = if ax <= Self::LIMIT_KNEE {
                x
            } else {
                let over = (ax - Self::LIMIT_KNEE) / headroom;
                x.signum() * (Self::LIMIT_KNEE + headroom * over.tanh())
            };
        }
    }
}

struct SpeakerDenoiseState {
    dec: *mut OpusDecoderRaw,
    enc: *mut OpusEncoderRaw,
    enhancer: Enhancer,
    leveler: PostDenoiseLeveler,
    last_frame_number: Option<u64>,
    last_packet_at: Option<Instant>,
    /// Earliest-seen real-time schedule anchor for this utterance: (time of frame `.1`, frame).
    /// Diagnostics only: it includes network jitter, so it must not drive the bypass decision.
    schedule_anchor: Option<(Instant, u64)>,
    /// Accumulated processing debt: sum of (processing time - audio duration), floored at 0.
    /// Only grows when this worker genuinely cannot keep up with real time.
    debt_us: u64,
    /// Utterance switched to DPDFNet-less processing because the debt exceeded the budget.
    bypass: bool,
    stats: UtteranceStats,
    in_pcm: Vec<f32>,
    out_pcm: Vec<f32>,
}

#[derive(Default)]
struct UtteranceStats {
    packets: u32,
    bypassed_packets: u32,
    proc_sum_us: u64,
    proc_max_us: u64,
    debt_max_us: u64,
    arrival_lag_max_ms: u64,
}

// SAFETY: Access to SpeakerDenoiseState is strictly serialized by its Mutex.
unsafe impl Send for SpeakerDenoiseState {}

impl Drop for SpeakerDenoiseState {
    fn drop(&mut self) {
        if !self.dec.is_null() {
            unsafe { opus_decoder_destroy(self.dec) };
        }
        if !self.enc.is_null() {
            unsafe { opus_encoder_destroy(self.enc) };
        }
    }
}

impl SpeakerDenoiseState {
    fn new(cfg: DenoiseConfig) -> Result<Self, String> {
        Self::with_net(cfg, Net::shared()?)
    }

    /// New speaker on the shared model: only its own codec and recurrent state are allocated.
    fn with_net(cfg: DenoiseConfig, net: Arc<Net>) -> Result<Self, String> {
        let mut dec_err: c_int = 0;
        let dec = unsafe { opus_decoder_create(SAMPLE_RATE, 1, &mut dec_err) };
        if dec.is_null() || dec_err != 0 {
            return Err(format!("opus_decoder_create failed: {dec_err}"));
        }

        let mut enc_err: c_int = 0;
        let enc = unsafe {
            opus_encoder_create(SAMPLE_RATE, 1, OPUS_APPLICATION_VOIP, &mut enc_err)
        };
        if enc.is_null() || enc_err != 0 {
            unsafe { opus_decoder_destroy(dec) };
            return Err(format!("opus_encoder_create failed: {enc_err}"));
        }

        unsafe {
            let _ = opus_encoder_ctl(enc, OPUS_SET_BITRATE_REQUEST, cfg.bitrate as c_int);
            let _ = opus_encoder_ctl(enc, OPUS_SET_VBR_REQUEST, 1 as c_int);
            let _ = opus_encoder_ctl(enc, OPUS_SET_COMPLEXITY_REQUEST, 5 as c_int);
            let _ = opus_encoder_ctl(enc, OPUS_SET_DTX_REQUEST, 0 as c_int);
            let _ = opus_encoder_ctl(enc, OPUS_SET_INBAND_FEC_REQUEST, 1 as c_int);
            let _ = opus_encoder_ctl(enc, OPUS_SET_PACKET_LOSS_PERC_REQUEST, 5 as c_int);
            let _ = opus_encoder_ctl(enc, OPUS_SET_SIGNAL_REQUEST, OPUS_SIGNAL_VOICE);
        }

        Ok(Self {
            dec,
            enc,
            enhancer: Enhancer::new(net),
            leveler: PostDenoiseLeveler::new(),
            last_frame_number: None,
            last_packet_at: None,
            schedule_anchor: None,
            debt_us: 0,
            bypass: false,
            stats: UtteranceStats::default(),
            in_pcm: vec![0.0f32; MAX_FRAME_SAMPLES],
            out_pcm: vec![0.0f32; MAX_FRAME_SAMPLES],
        })
    }

    /// Resets the DPDFNet recurrent state, leveler, sequence guard and Opus codec state, so the
    /// next PTT utterance starts as if from a fresh model.
    fn reset_utterance(&mut self) {
        let s = std::mem::take(&mut self.stats);
        if s.packets > 0 {
            eprintln!(
                "[rustptt-denoise] utterance: packets={} proc_avg={:.2}ms proc_max={:.2}ms \
                 debt_max={}ms bypassed={} arrival_lag_max={}ms",
                s.packets,
                s.proc_sum_us as f64 / 1000.0 / f64::from(s.packets),
                s.proc_max_us as f64 / 1000.0,
                s.debt_max_us / 1000,
                s.bypassed_packets,
                s.arrival_lag_max_ms,
            );
        }
        self.enhancer.reset();
        self.leveler.reset();
        self.last_frame_number = None;
        self.last_packet_at = None;
        self.schedule_anchor = None;
        self.debt_us = 0;
        self.bypass = false;
        unsafe {
            let _ = opus_decoder_ctl(self.dec, OPUS_RESET_STATE);
            let _ = opus_encoder_ctl(self.enc, OPUS_RESET_STATE);
        }
    }

    fn is_stale_or_duplicate(&mut self, frame_number: u64) -> bool {
        let now = Instant::now();
        if let Some(prev_at) = self.last_packet_at {
            if now.duration_since(prev_at) >= Duration::from_millis(UTTERANCE_GAP_RESET_MS) {
                // Previous utterance terminator was lost; reset cleanly for the new PTT utterance.
                self.reset_utterance();
            }
        }
        if let Some(prev) = self.last_frame_number {
            if frame_number <= prev && prev.saturating_sub(frame_number) < DUPLICATE_SEQ_WINDOW {
                return true;
            }
        }
        self.last_frame_number = Some(frame_number);
        self.last_packet_at = Some(now);
        false
    }

    /// How far behind its real-time schedule this packet is being processed. The schedule is
    /// anchored on the earliest arrival seen in the utterance, so it measures network jitter plus
    /// worker queueing/processing backlog.
    fn schedule_lag(&mut self, frame_number: u64, now: Instant) -> Duration {
        let (anchor_at, anchor_frame) = *self.schedule_anchor.get_or_insert((now, frame_number));
        let offset_ms = frame_number.saturating_sub(anchor_frame).saturating_mul(FRAME_MS);
        let due = anchor_at + Duration::from_millis(offset_ms);
        if now < due {
            // Arrived earlier than the current anchor predicts: re-anchor on this packet.
            self.schedule_anchor = Some((now, frame_number));
            return Duration::ZERO;
        }
        now - due
    }

    fn process_opus(&mut self, frame_number: u64, in_opus: &[u8], out_opus: &mut [u8]) -> isize {
        if self.is_stale_or_duplicate(frame_number) {
            return RESULT_DROP_DUPLICATE;
        }
        let started = Instant::now();
        let lag_ms = self.schedule_lag(frame_number, started).as_millis() as u64;
        self.stats.arrival_lag_max_ms = self.stats.arrival_lag_max_ms.max(lag_ms);
        let result = self.decode_enhance_encode(in_opus, out_opus);
        if let Ok((_, n_samples)) = result {
            let proc_us = started.elapsed().as_micros() as u64;
            let audio_us = n_samples as u64 * 1_000_000 / SAMPLE_RATE as u64;
            self.debt_us = (self.debt_us + proc_us).saturating_sub(audio_us);
            self.stats.packets += 1;
            self.stats.proc_sum_us += proc_us;
            self.stats.proc_max_us = self.stats.proc_max_us.max(proc_us);
            self.stats.debt_max_us = self.stats.debt_max_us.max(self.debt_us);
            if self.bypass {
                self.stats.bypassed_packets += 1;
            } else if self.debt_us > PROCESSING_DEBT_BYPASS_US {
                self.bypass = true;
                eprintln!(
                    "[rustptt-denoise] Worker {} ms behind real time (CPU starved); skipping \
                     DPDFNet for the rest of this utterance",
                    self.debt_us / 1000
                );
            }
        }
        match result {
            Ok((encoded, _)) => encoded,
            Err(()) => RESULT_PASSTHROUGH,
        }
    }

    /// Opus decode -> DPDFNet (skipped while `bypass`) -> leveler -> Opus encode.
    /// Bypass keeps the same decoder/encoder so the forwarded stream never switches encoders.
    /// Returns (encoded bytes, decoded samples).
    fn decode_enhance_encode(&mut self, in_opus: &[u8], out_opus: &mut [u8]) -> Result<(isize, usize), ()> {
        let decoded = unsafe {
            opus_decode_float(
                self.dec,
                in_opus.as_ptr(),
                in_opus.len() as c_int,
                self.in_pcm.as_mut_ptr(),
                MAX_FRAME_SAMPLES as c_int,
                0,
            )
        };
        if decoded <= 0 {
            return Err(());
        }
        let n_samples = decoded as usize;
        if n_samples > MAX_FRAME_SAMPLES || !n_samples.is_multiple_of(HOP_SIZE) {
            return Err(());
        }

        if self.bypass {
            self.out_pcm[..n_samples].copy_from_slice(&self.in_pcm[..n_samples]);
        } else {
            let hops = self.in_pcm[..n_samples]
                .as_chunks::<HOP_SIZE>()
                .0
                .iter()
                .zip(self.out_pcm[..n_samples].as_chunks_mut::<HOP_SIZE>().0);
            for (noisy, enhanced) in hops {
                if let Err(err) = self.enhancer.process_hop(noisy, enhanced) {
                    eprintln!("[rustptt-denoise] {err}");
                    return Err(());
                }
            }
        }

        self.leveler.process_in_place(&mut self.out_pcm[..n_samples]);

        let encoded = unsafe {
            opus_encode_float(
                self.enc,
                self.out_pcm.as_ptr(),
                n_samples as c_int,
                out_opus.as_mut_ptr(),
                out_opus.len() as c_int,
            )
        };
        if encoded > 0 {
            Ok((encoded as isize, n_samples))
        } else {
            Err(())
        }
    }
}

struct ServerDenoiseEngine {
    cfg: DenoiseConfig,
    sessions: RwLock<HashMap<u32, Arc<Mutex<SpeakerDenoiseState>>>>,
    idle_pool: Mutex<Vec<Arc<Mutex<SpeakerDenoiseState>>>>,
}

impl ServerDenoiseEngine {
    fn new() -> Self {
        let cfg = DenoiseConfig::from_env();
        if cfg.enabled {
            eprintln!(
                "[rustptt-denoise] Initialized DPDFNet baseline (16kHz, bitrate={}bps)",
                cfg.bitrate
            );
        } else {
            eprintln!("[rustptt-denoise] Disabled via RUSTPTT_DENOISE_ENABLED=false");
        }
        Self {
            cfg,
            sessions: RwLock::new(HashMap::with_capacity(16)),
            idle_pool: Mutex::new(Vec::with_capacity(MAX_POOL_SIZE)),
        }
    }

    fn prewarm_pool(&self) -> Result<usize, String> {
        let mut pool = self
            .idle_pool
            .lock()
            .map_err(|_| "idle_pool mutex poisoned".to_string())?;
        while pool.len() < PREWARM_POOL_SIZE {
            let state = SpeakerDenoiseState::new(self.cfg)?;
            pool.push(Arc::new(Mutex::new(state)));
        }
        Ok(pool.len())
    }

    fn get_or_create_session(&self, session_id: u32) -> Option<Arc<Mutex<SpeakerDenoiseState>>> {
        if let Ok(read_guard) = self.sessions.read() {
            if let Some(slot) = read_guard.get(&session_id) {
                return Some(Arc::clone(slot));
            }
        }
        // Fast-path: grab a pre-warmed instance from the pool (0 ms cold start)
        let pooled = self
            .idle_pool
            .lock()
            .ok()
            .and_then(|mut pool| pool.pop());

        let mut write_guard = self.sessions.write().ok()?;
        if let Some(slot) = write_guard.get(&session_id) {
            if let Some(extra) = pooled {
                if let Ok(mut pool) = self.idle_pool.lock() {
                    if pool.len() < MAX_POOL_SIZE {
                        pool.push(extra);
                    }
                }
            }
            return Some(Arc::clone(slot));
        }
        if write_guard.len() >= MAX_SESSIONS {
            if let Some(extra) = pooled {
                if let Ok(mut pool) = self.idle_pool.lock() {
                    if pool.len() < MAX_POOL_SIZE {
                        pool.push(extra);
                    }
                }
            }
            return None;
        }
        let arc = match pooled {
            Some(existing) => existing,
            None => match SpeakerDenoiseState::new(self.cfg) {
                Ok(state) => Arc::new(Mutex::new(state)),
                Err(err) => {
                    eprintln!("[rustptt-denoise] Failed to init session {session_id}: {err}");
                    return None;
                }
            },
        };
        write_guard.insert(session_id, Arc::clone(&arc));
        Some(arc)
    }

    fn reset_session_utterance(&self, session_id: u32) {
        let slot = self
            .sessions
            .read()
            .ok()
            .and_then(|guard| guard.get(&session_id).cloned());
        if let Some(slot) = slot {
            if let Ok(mut state) = slot.lock() {
                state.reset_utterance();
            }
        }
    }

    fn remove_session(&self, session_id: u32) {
        let removed = self
            .sessions
            .write()
            .ok()
            .and_then(|mut guard| guard.remove(&session_id));
        if let Some(slot) = removed {
            if let Ok(mut state) = slot.lock() {
                state.reset_utterance();
            }
            if let Ok(mut pool) = self.idle_pool.lock() {
                if pool.len() < MAX_POOL_SIZE {
                    pool.push(slot);
                }
            }
        }
    }
}

// ---- Rust API (pure-Rust RustPTT-Server) ----------------------------------------------------

/// Largest Opus packet [`Speaker::process`] produces; size the output buffer with this.
pub const MAX_OPUS_PACKET: usize = 4096;

/// The DPDFNet model. The graph is loaded once per process and shared by every [`Model`] and
/// [`Speaker`]; build a `Model` at startup so the first speaker does not pay for the load.
pub struct Model {
    cfg: DenoiseConfig,
    net: Arc<Net>,
}

impl Model {
    pub fn new(cfg: DenoiseConfig) -> Result<Self, String> {
        Ok(Self { cfg, net: Net::shared()? })
    }

    /// Fresh per-speaker state (own Opus decoder/encoder and model state).
    pub fn speaker(&self) -> Result<Speaker, String> {
        SpeakerDenoiseState::with_net(self.cfg, Arc::clone(&self.net)).map(Speaker)
    }
}

/// What to forward for one voice packet.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Forward the denoised Opus packet: the first `n` bytes of the output buffer.
    Encoded(usize),
    /// Duplicate or stale out-of-order packet: forward nothing.
    Drop,
    /// Could not decode/encode: forward the original packet unchanged.
    Passthrough,
}

/// One speaker's denoising state: Opus decode -> DPDFNet -> leveler -> Opus encode, with
/// the duplicate guard, 1.5 s utterance reset and CPU-debt bypass of the C++ integration.
/// Feed one speaker's packets in order from a single thread.
pub struct Speaker(SpeakerDenoiseState);

impl Speaker {
    pub fn process(&mut self, frame_number: u64, opus: &[u8], out: &mut [u8]) -> Outcome {
        match self.0.process_opus(frame_number, opus, out) {
            n if n > 0 => Outcome::Encoded(n as usize),
            RESULT_DROP_DUPLICATE => Outcome::Drop,
            _ => Outcome::Passthrough,
        }
    }

    /// Call after the utterance's last packet (PTT released) so the next one starts clean.
    pub fn reset_utterance(&mut self) {
        self.0.reset_utterance();
    }

    /// True while the current utterance runs without the model because CPU debt ran over budget.
    pub fn bypassing(&self) -> bool {
        self.0.bypass
    }

    /// Packets of the current utterance handled without the model. It restarts from 0 with each
    /// utterance (and after the 1.5 s reset), so compare it before and after one `process` call.
    pub fn bypassed_packets(&self) -> u32 {
        self.0.stats.bypassed_packets
    }
}

// ---- C API (C++ Murmur fork) ----------------------------------------------------------------

static ENGINE: OnceLock<ServerDenoiseEngine> = OnceLock::new();

fn engine() -> &'static ServerDenoiseEngine {
    ENGINE.get_or_init(ServerDenoiseEngine::new)
}

#[no_mangle]
pub extern "C" fn rustptt_denoise_init() -> c_int {
    let eng = engine();
    if !eng.cfg.enabled {
        return 0;
    }
    match eng.prewarm_pool() {
        Ok(count) => {
            eprintln!(
                "[rustptt-denoise] DPDFNet model warmup OK (prewarmed_pool={count})"
            );
            1
        }
        Err(err) => {
            eprintln!("[rustptt-denoise] Warmup failed (falling back to passthrough): {err}");
            0
        }
    }
}

/// # Safety
/// `in_opus` must point to `in_len` readable bytes and `out_opus` to `out_cap` writable bytes
/// (either may be null only with a zero length), valid for the duration of the call.
#[no_mangle]
pub unsafe extern "C" fn rustptt_denoise_opus_packet(
    session_id: u32,
    frame_number: u64,
    in_opus: *const u8,
    in_len: usize,
    is_terminator: bool,
    out_opus: *mut u8,
    out_cap: usize,
) -> isize {
    let eng = engine();
    if !eng.cfg.enabled {
        return 0;
    }
    if in_opus.is_null() || in_len == 0 || out_opus.is_null() || out_cap == 0 {
        if is_terminator {
            eng.reset_session_utterance(session_id);
        }
        return 0;
    }

    let in_slice = std::slice::from_raw_parts(in_opus, in_len);
    let out_slice = std::slice::from_raw_parts_mut(out_opus, out_cap);

    let result = match eng.get_or_create_session(session_id) {
        Some(slot) => match slot.lock() {
            Ok(mut state) => {
                let res = state.process_opus(frame_number, in_slice, out_slice);
                if is_terminator {
                    state.reset_utterance();
                }
                res
            }
            Err(_) => -1,
        },
        None => -1,
    };

    result
}

#[no_mangle]
pub extern "C" fn rustptt_denoise_remove_session(session_id: u32) {
    if let Some(eng) = ENGINE.get() {
        eng.remove_session(session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOPS_PER_UTTERANCE: usize = 100; // 1 s

    /// Voiced speech-like signal: 140 Hz harmonic series with a 4 Hz syllable envelope.
    fn voiced_hop(hop_index: usize) -> Vec<f32> {
        (0..HOP_SIZE)
            .map(|i| {
                let t = (hop_index * HOP_SIZE + i) as f32 / SAMPLE_RATE as f32;
                let env = 0.5 + 0.5 * (2.0 * std::f32::consts::PI * 4.0 * t).sin();
                let voice: f32 = (1..=20)
                    .map(|k| (2.0 * std::f32::consts::PI * 140.0 * k as f32 * t).sin() / k as f32)
                    .sum();
                0.15 * env * voice
            })
            .collect()
    }

    /// Microphone noise floor around -65 dBFS (deterministic LCG).
    fn quiet_hop(seed: &mut u32) -> Vec<f32> {
        (0..HOP_SIZE)
            .map(|_| {
                *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (*seed >> 8) as f32 / (1u32 << 24) as f32 * 1e-3 - 5e-4
            })
            .collect()
    }

    fn enhance(state: &mut SpeakerDenoiseState, noisy: &[f32]) -> Vec<f32> {
        let mut out = vec![0.0f32; HOP_SIZE];
        state.enhancer.process_hop(noisy, &mut out).unwrap();
        out
    }

    fn dbfs(samples: &[f32]) -> f32 {
        let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
        20.0 * (rms + 1e-12).log10()
    }

    /// Regression: after many PTT utterances, a silent utterance must not replay the tail of the
    /// previous one. DeepFilterNet3's `DfTract::init()` never cleared its noisy-spectrum ring
    /// buffer and leaked old speech this way; the reset must leave no trace of earlier audio.
    #[test]
    fn utterance_reset_does_not_replay_previous_speech() {
        let cfg = DenoiseConfig { enabled: true, bitrate: 32_000 };
        let mut state = SpeakerDenoiseState::new(cfg).expect("state");
        for utterance in 0..15 {
            for hop in 0..HOPS_PER_UTTERANCE {
                enhance(&mut state, &voiced_hop(utterance * HOPS_PER_UTTERANCE + hop));
            }
            state.reset_utterance();
        }

        let mut seed = 1u32;
        let silent_out: Vec<f32> = (0..HOPS_PER_UTTERANCE)
            .flat_map(|_| enhance(&mut state, &quiet_hop(&mut seed)))
            .collect();
        let level = dbfs(&silent_out);
        assert!(level < -50.0, "silent utterance after resets leaked {level:.1} dBFS of old speech");
    }
}
