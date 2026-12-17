//! Server-side 48 kHz DeepFilterNet3-LL neural speech enhancement for RustPTT-Server.
//!
//! Hooks directly into `Server::processMsg` (covering both Wi-Fi UDP and 4G TCP UDPTunnel):
//! Opus (48 kHz) -> decode_float -> DeepFilterNet3-LL (10 ms / 480 samples) -> encode_float -> Opus.

use std::collections::HashMap;
use std::ffi::c_int;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use df::tract::{DfParams, DfTract, ReduceMask, RuntimeParams};
use ndarray::{ArrayView2, ArrayViewMut2};

const SAMPLE_RATE: c_int = 48_000;
const HOP_SIZE: usize = 480; // 10 ms @ 48 kHz
const MAX_FRAME_SAMPLES: usize = 5760; // 120 ms max Opus packet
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

#[repr(C)]
struct OpusDecoderRaw {
    _private: [u8; 0],
}

#[repr(C)]
struct OpusEncoderRaw {
    _private: [u8; 0],
}

#[link(name = "opus")]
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

#[derive(Clone, Copy)]
struct DenoiseConfig {
    enabled: bool,
    atten_limit_db: f32,
    bitrate: i32,
    post_filter_beta: f32,
}

impl DenoiseConfig {
    fn from_env() -> Self {
        let enabled = std::env::var("RUSTPTT_DENOISE_ENABLED")
            .map(|v| !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
            .unwrap_or(true);
        let atten_limit_db = std::env::var("RUSTPTT_DENOISE_ATTEN_LIMIT_DB")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .map(|v| v.clamp(0.0, 100.0))
            .unwrap_or(30.0);
        let bitrate = std::env::var("RUSTPTT_DENOISE_BITRATE")
            .ok()
            .and_then(|v| v.parse::<i32>().ok())
            .map(|v| v.clamp(12_000, 96_000))
            .unwrap_or(32_000);
        let post_filter_beta = std::env::var("RUSTPTT_DENOISE_POST_FILTER")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .map(|v| v.clamp(0.0, 0.05))
            .unwrap_or(0.0);
        Self {
            enabled,
            atten_limit_db,
            bitrate,
            post_filter_beta,
        }
    }
}

/// Single clean post-DeepFilterNet3 speech-gated RMS leveler + soft peak limiter.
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
    df: DfTract,
    leveler: PostDenoiseLeveler,
    last_frame_number: Option<u64>,
    last_packet_at: Option<Instant>,
    in_pcm: Vec<f32>,
    out_pcm: Vec<f32>,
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

        let df_params = DfParams::default();
        let r_params = RuntimeParams::default_with_ch(1)
            .with_atten_lim(cfg.atten_limit_db)
            .with_post_filter(cfg.post_filter_beta)
            .with_mask_reduce(ReduceMask::MAX);
        let df = DfTract::new(df_params, &r_params).map_err(|e| {
            unsafe {
                opus_decoder_destroy(dec);
                opus_encoder_destroy(enc);
            }
            format!("DfTract::new failed: {e}")
        })?;

        Ok(Self {
            dec,
            enc,
            df,
            leveler: PostDenoiseLeveler::new(),
            last_frame_number: None,
            last_packet_at: None,
            in_pcm: vec![0.0f32; MAX_FRAME_SAMPLES],
            out_pcm: vec![0.0f32; MAX_FRAME_SAMPLES],
        })
    }

    /// Resets per-utterance RNN/STFT, leveler, sequence guard and Opus codec state in < 0.1 ms
    /// without rebuilding the compiled DeepFilterNet3 tract graph (~930 ms).
    fn reset_utterance(&mut self) {
        let _ = self.df.init();
        self.leveler.reset();
        self.last_frame_number = None;
        self.last_packet_at = None;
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

    fn process_opus(&mut self, frame_number: u64, in_opus: &[u8], out_opus: &mut [u8]) -> isize {
        if self.is_stale_or_duplicate(frame_number) {
            return RESULT_DROP_DUPLICATE;
        }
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
            return -1;
        }
        let n_samples = decoded as usize;
        if n_samples > MAX_FRAME_SAMPLES || n_samples % HOP_SIZE != 0 {
            return -1;
        }

        let mut offset = 0usize;
        while offset < n_samples {
            let Ok(noisy) =
                ArrayView2::from_shape((1, HOP_SIZE), &self.in_pcm[offset..offset + HOP_SIZE])
            else {
                return -1;
            };
            let Ok(enh) = ArrayViewMut2::from_shape(
                (1, HOP_SIZE),
                &mut self.out_pcm[offset..offset + HOP_SIZE],
            ) else {
                return -1;
            };
            if self.df.process(noisy, enh).is_err() {
                return -1;
            }
            offset += HOP_SIZE;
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
            encoded as isize
        } else {
            -1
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
                "[rustptt-denoise] Initialized DeepFilterNet3-LL (48kHz, atten_limit={:.1}dB, post_filter={:.3}, bitrate={}bps)",
                cfg.atten_limit_db, cfg.post_filter_beta, cfg.bitrate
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
                "[rustptt-denoise] DeepFilterNet3-LL model warmup OK (prewarmed_pool={count})"
            );
            1
        }
        Err(err) => {
            eprintln!("[rustptt-denoise] Warmup failed (falling back to passthrough): {err}");
            0
        }
    }
}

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
