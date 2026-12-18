//! Runs a recording through the server's voice path, as a real call would:
//! client Opus encode (40 kbps VOIP, 20 ms, the app default) -> rustptt_denoise::Speaker
//! (decode, DeepFilterNet3, leveler, re-encode) -> decode.
//!
//! Usage: denoise_file IN.f32 OUT.f32 [--bypass]
//!   IN/OUT are raw 48 kHz mono f32le. --bypass skips the server entirely (client Opus only),
//!   giving the codec-matched "no denoise" reference.
//! Settings come from the same RUSTPTT_DENOISE_* variables as the server.

use std::ffi::c_int;
use std::os::raw::c_void;

use rustptt_denoise::{DenoiseConfig, Model, Outcome, MAX_OPUS_PACKET};

const SR: c_int = 48_000;
const FRAME: usize = 960; // 20 ms
const OPUS_APPLICATION_VOIP: c_int = 2048;
const OPUS_SET_BITRATE_REQUEST: c_int = 4002;

#[link(name = "opus")]
extern "C" {
    fn opus_encoder_create(fs: c_int, ch: c_int, app: c_int, err: *mut c_int) -> *mut c_void;
    fn opus_encoder_ctl(st: *mut c_void, request: c_int, ...) -> c_int;
    fn opus_encode_float(st: *mut c_void, pcm: *const f32, n: c_int, out: *mut u8, max: i32) -> i32;
    fn opus_decoder_create(fs: c_int, ch: c_int, err: *mut c_int) -> *mut c_void;
    fn opus_decode_float(st: *mut c_void, data: *const u8, len: i32, pcm: *mut f32, n: c_int, fec: c_int) -> c_int;
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (inp, outp) = (&args[0], &args[1]);
    let bypass = args.iter().any(|a| a == "--bypass");

    let bytes = std::fs::read(inp)?;
    let pcm: Vec<f32> = bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();

    let mut err = 0;
    let enc = unsafe { opus_encoder_create(SR, 1, OPUS_APPLICATION_VOIP, &mut err) };
    assert!(!enc.is_null() && err == 0, "opus_encoder_create {err}");
    unsafe { opus_encoder_ctl(enc, OPUS_SET_BITRATE_REQUEST, 40_000 as c_int) };
    let dec = unsafe { opus_decoder_create(SR, 1, &mut err) };
    assert!(!dec.is_null() && err == 0, "opus_decoder_create {err}");

    let model = Model::new(DenoiseConfig::from_env())?;
    let mut speaker = model.speaker()?;

    let mut out = Vec::with_capacity(pcm.len());
    let mut client_pkt = [0u8; MAX_OPUS_PACKET];
    let mut server_pkt = [0u8; MAX_OPUS_PACKET];
    let mut frame = [0f32; FRAME];
    let mut decoded = [0f32; FRAME * 6];
    let (mut encoded, mut passed) = (0usize, 0usize);
    for (i, chunk) in pcm.chunks(FRAME).enumerate() {
        frame.fill(0.0);
        frame[..chunk.len()].copy_from_slice(chunk);
        let n = unsafe { opus_encode_float(enc, frame.as_ptr(), FRAME as c_int, client_pkt.as_mut_ptr(), MAX_OPUS_PACKET as i32) };
        assert!(n > 0, "opus_encode_float {n}");
        let client = &client_pkt[..n as usize];
        let relayed: &[u8] = if bypass {
            client
        } else {
            match speaker.process(i as u64 * 2, client, &mut server_pkt) {
                Outcome::Encoded(len) => { encoded += 1; &server_pkt[..len] }
                Outcome::Passthrough => { passed += 1; client }
                Outcome::Drop => continue,
            }
        };
        let got = unsafe { opus_decode_float(dec, relayed.as_ptr(), relayed.len() as i32, decoded.as_mut_ptr(), decoded.len() as c_int, 0) };
        assert!(got > 0, "opus_decode_float {got}");
        out.extend_from_slice(&decoded[..got as usize]);
    }
    speaker.reset_utterance();
    let raw: Vec<u8> = out.iter().flat_map(|s| s.to_le_bytes()).collect();
    std::fs::write(outp, raw)?;
    eprintln!("{inp}: {} packets, denoised {encoded}, passthrough {passed}", pcm.len().div_ceil(FRAME));
    Ok(())
}
