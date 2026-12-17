//! Server-side 48 kHz DeepFilterNet3-LL neural speech enhancement for RustPTT-Server.
//!
//! Hooks directly into `Server::processMsg` (covering both Wi-Fi UDP and 4G TCP UDPTunnel):
//! Opus (48 kHz) -> decode_float -> DeepFilterNet3-LL (10 ms / 480 samples) -> encode_float -> Opus.

use std::collections::HashMap;
use std::ffi::c_int;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use deep_filter::tract::{DfParams, DfTract, ReduceMask, RuntimeParams};
use ndarray::{ArrayView2, ArrayViewMut2};

const SAMPLE_RATE: c_int = 48_000;
const HOP_SIZE: usize = 480; // 10 ms @ 48 kHz
const MAX_FRAME_SAMPLES: usize = 5760; // 120 ms max Opus packet
const OPUS_APPLICATION_VOIP: c_int = 2048;
const OPUS_SET_BITRATE_REQUEST: c_int = 4002;
const OPUS_SET_COMPLEXITY_REQUEST: c_int = 4010;
const OPUS_SET_DTX_REQUEST: c_int = 4016;
const OPUS_SET_INBAND_FEC_REQUEST: c_int = 4012;
const MAX_SESSIONS: usize = 128;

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
            .unwrap_or(60.0);
        let bitrate = std::env::var("RUSTPTT_DENOISE_BITRATE")
            .ok()
            .and_then(|v| v.parse::<i32>().ok())
            .map(|v| v.clamp(12_000, 96_000))
            .unwrap_or(32_000);
        let post_filter_beta = std::env::var("RUSTPTT_DENOISE_POST_FILTER")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .map(|v| v.clamp(0.0, 0.05))
            .unwrap_or(0.02);
        Self {
            enabled,
            atten_limit_db,
            bitrate,
            post_filter_beta,
        }
    }
}

struct SpeakerDenoiseState {
    dec: *mut OpusDecoderRaw,
    enc: *mut OpusEncoderRaw,
    df: DfTract,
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
            let _ = opus_encoder_ctl(enc, OPUS_SET_COMPLEXITY_REQUEST, 8 as c_int);
            let _ = opus_encoder_ctl(enc, OPUS_SET_DTX_REQUEST, 0 as c_int);
            let _ = opus_encoder_ctl(enc, OPUS_SET_INBAND_FEC_REQUEST, 1 as c_int);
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
            in_pcm: vec![0.0f32; MAX_FRAME_SAMPLES],
            out_pcm: vec![0.0f32; MAX_FRAME_SAMPLES],
        })
    }

    fn process_opus(&mut self, in_opus: &[u8], out_opus: &mut [u8]) -> Option<usize> {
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
            return None;
        }
        let n_samples = decoded as usize;
        if n_samples > MAX_FRAME_SAMPLES || n_samples % HOP_SIZE != 0 {
            return None;
        }

        let mut offset = 0usize;
        while offset < n_samples {
            let noisy = ArrayView2::from_shape((1, HOP_SIZE), &self.in_pcm[offset..offset + HOP_SIZE])
                .ok()?;
            let enh = ArrayViewMut2::from_shape(
                (1, HOP_SIZE),
                &mut self.out_pcm[offset..offset + HOP_SIZE],
            )
            .ok()?;
            if self.df.process(noisy, enh).is_err() {
                return None;
            }
            offset += HOP_SIZE;
        }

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
            Some(encoded as usize)
        } else {
            None
        }
    }
}

struct ServerDenoiseEngine {
    cfg: DenoiseConfig,
    sessions: RwLock<HashMap<u32, Arc<Mutex<SpeakerDenoiseState>>>>,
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
        }
    }

    fn get_or_create_session(&self, session_id: u32) -> Option<Arc<Mutex<SpeakerDenoiseState>>> {
        if let Ok(read_guard) = self.sessions.read() {
            if let Some(slot) = read_guard.get(&session_id) {
                return Some(Arc::clone(slot));
            }
        }
        let mut write_guard = self.sessions.write().ok()?;
        if let Some(slot) = write_guard.get(&session_id) {
            return Some(Arc::clone(slot));
        }
        if write_guard.len() >= MAX_SESSIONS {
            return None;
        }
        match SpeakerDenoiseState::new(self.cfg) {
            Ok(state) => {
                let arc = Arc::new(Mutex::new(state));
                write_guard.insert(session_id, Arc::clone(&arc));
                Some(arc)
            }
            Err(err) => {
                eprintln!("[rustptt-denoise] Failed to init session {session_id}: {err}");
                None
            }
        }
    }

    fn remove_session(&self, session_id: u32) {
        if let Ok(mut write_guard) = self.sessions.write() {
            write_guard.remove(&session_id);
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
    // Warm up model graph verification once at boot by constructing & dropping a probe session.
    match SpeakerDenoiseState::new(eng.cfg) {
        Ok(_) => {
            eprintln!("[rustptt-denoise] DeepFilterNet3-LL model warmup OK");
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
            eng.remove_session(session_id);
        }
        return 0;
    }

    let in_slice = std::slice::from_raw_parts(in_opus, in_len);
    let out_slice = std::slice::from_raw_parts_mut(out_opus, out_cap);

    let result = match eng.get_or_create_session(session_id) {
        Some(slot) => match slot.lock() {
            Ok(mut state) => match state.process_opus(in_slice, out_slice) {
                Some(n) => n as isize,
                None => -1,
            },
            Err(_) => -1,
        },
        None => -1,
    };

    if is_terminator {
        eng.remove_session(session_id);
    }
    result
}

#[no_mangle]
pub extern "C" fn rustptt_denoise_remove_session(session_id: u32) {
    if let Some(eng) = ENGINE.get() {
        eng.remove_session(session_id);
    }
}
