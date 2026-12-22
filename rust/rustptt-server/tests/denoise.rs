//! Server-side denoising end to end. Only built with `--features denoise` (needs libopus).
#![cfg(feature = "denoise")]

mod common;

use common::*;
use rustptt_server::proto::MsgType;
use rustptt_server::voice;
use std::ffi::c_int;
use std::time::Duration;

#[repr(C)]
struct OpusEncoder {
    _p: [u8; 0],
}
#[repr(C)]
struct OpusDecoder {
    _p: [u8; 0],
}

#[link(name = "opus")]
extern "C" {
    fn opus_encoder_create(fs: c_int, channels: c_int, application: c_int, error: *mut c_int) -> *mut OpusEncoder;
    fn opus_encode_float(st: *mut OpusEncoder, pcm: *const f32, frame: c_int, data: *mut u8, max: c_int) -> c_int;
    fn opus_encoder_destroy(st: *mut OpusEncoder);
    fn opus_decoder_create(fs: c_int, channels: c_int, error: *mut c_int) -> *mut OpusDecoder;
    fn opus_decode_float(st: *mut OpusDecoder, data: *const u8, len: c_int, pcm: *mut f32, frame: c_int, fec: c_int) -> c_int;
    fn opus_decoder_destroy(st: *mut OpusDecoder);
}

const FRAME: usize = 960; // 20 ms at 48 kHz, like the app
const OPUS_APPLICATION_VOIP: c_int = 2048;

/// `n` 20 ms Opus frames of white noise at about -20 dBFS (deterministic).
fn noise_frames(n: usize) -> Vec<Vec<u8>> {
    let mut seed = 12345u32;
    let mut err = 0;
    let enc = unsafe { opus_encoder_create(48_000, 1, OPUS_APPLICATION_VOIP, &mut err) };
    assert!(!enc.is_null() && err == 0);
    let frames = (0..n)
        .map(|_| {
            let pcm: Vec<f32> = (0..FRAME)
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    ((seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.35
                })
                .collect();
            let mut out = vec![0u8; 1500];
            let len = unsafe { opus_encode_float(enc, pcm.as_ptr(), FRAME as c_int, out.as_mut_ptr(), out.len() as c_int) };
            assert!(len > 0);
            out.truncate(len as usize);
            out
        })
        .collect();
    unsafe { opus_encoder_destroy(enc) };
    frames
}

/// Decodes a stream of Opus frames; returns the RMS level in dBFS of each frame.
fn levels_dbfs(frames: &[Vec<u8>]) -> Vec<f32> {
    let mut err = 0;
    let dec = unsafe { opus_decoder_create(48_000, 1, &mut err) };
    assert!(!dec.is_null() && err == 0);
    let mut pcm = vec![0f32; 5760];
    let levels = frames
        .iter()
        .map(|f| {
            let n = unsafe { opus_decode_float(dec, f.as_ptr(), f.len() as c_int, pcm.as_mut_ptr(), pcm.len() as c_int, 0) };
            assert_eq!(n, FRAME as c_int, "relayed frame must decode to 20 ms");
            let rms = (pcm[..FRAME].iter().map(|s| s * s).sum::<f32>() / FRAME as f32).sqrt();
            20.0 * (rms + 1e-9).log10()
        })
        .collect();
    unsafe { opus_decoder_destroy(dec) };
    levels
}

fn avg(v: &[f32]) -> f32 {
    v.iter().sum::<f32>() / v.len() as f32
}

async fn denoise_server(dir: &std::path::Path) -> rustptt_server::RunningServer {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let mut cfg = test_config(dir);
    cfg.denoise = true;
    cfg.denoise_workers = 1;
    start(cfg).await
}

async fn client(addr: std::net::SocketAddr, name: &str) -> TestClient {
    let mut c = connect_tls(addr, &Identity::new()).await;
    c.login(name, "").await.expect("login");
    c
}

#[tokio::test(flavor = "multi_thread")]
async fn noise_is_suppressed_and_stream_framing_kept() {
    let dir = tempfile::tempdir().unwrap();
    let srv = denoise_server(dir.path()).await;
    let mut alice = client(srv.addr, "Alice").await;
    let mut bob = client(srv.addr, "Bob").await;
    alice.expect(MsgType::UserState).await; // Bob joined

    let sent = noise_frames(50); // 1 s
    let last = sent.len() - 1;
    alice.take_floor().await;
    for (i, opus) in sent.iter().enumerate() {
        alice.tunnel(&voice::build_opus(0, 2 * i as u64, opus, i == last)).await;
    }

    let mut got = Vec::new();
    for (i, original) in sent.iter().enumerate() {
        let (session, seq, opus, terminator) = parse_relayed(&bob.expect(MsgType::UdpTunnel).await);
        assert_eq!((session, seq, terminator), (alice.session, 2 * i as u64, i == last));
        assert_ne!(&opus, original, "frame {i} was relayed without denoising");
        got.push(opus);
    }

    // The denoiser needs a few frames to adapt; judge the second half.
    let input = avg(&levels_dbfs(&sent)[25..]);
    let output = avg(&levels_dbfs(&got)[25..]);
    assert!(output < input - 15.0, "noise not suppressed: input {input:.1} dBFS, output {output:.1} dBFS");
    srv.shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn duplicates_dropped_and_empty_final_packet_relayed() {
    let dir = tempfile::tempdir().unwrap();
    let srv = denoise_server(dir.path()).await;
    let mut alice = client(srv.addr, "Alice").await;
    let mut bob = client(srv.addr, "Bob").await;
    alice.expect(MsgType::UserState).await;

    let frames = noise_frames(3);
    alice.take_floor().await;
    alice.tunnel(&voice::build_opus(0, 10, &frames[0], false)).await;
    alice.tunnel(&voice::build_opus(0, 12, &frames[1], false)).await;
    alice.tunnel(&voice::build_opus(0, 10, &frames[0], false)).await; // duplicate
    alice.tunnel(&voice::build_opus(0, 14, &[], true)).await; // PTT released: empty final packet

    let mut got = Vec::new();
    for _ in 0..3 {
        let (_, seq, opus, terminator) = parse_relayed(&bob.expect(MsgType::UdpTunnel).await);
        got.push((seq, opus.is_empty(), terminator));
    }
    assert_eq!(got, vec![(10, false, false), (12, false, false), (14, true, true)]);
    bob.expect_none(MsgType::UdpTunnel, Duration::from_millis(300)).await;

    // The next utterance starts clean: its sequence numbers restart below the last one.
    // (A terminator frees the floor only after voice of the same hold, so the spurt has one.)
    alice.take_floor().await;
    alice.tunnel(&voice::build_opus(0, 0, &frames[2], false)).await;
    alice.tunnel(&voice::build_opus(0, 2, &[], true)).await;
    let (_, seq, opus, terminator) = parse_relayed(&bob.expect(MsgType::UdpTunnel).await);
    assert_eq!((seq, opus.is_empty(), terminator), (0, false, false));
    let (_, seq, opus, terminator) = parse_relayed(&bob.expect(MsgType::UdpTunnel).await);
    assert_eq!((seq, opus.is_empty(), terminator), (2, true, true));
    srv.shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread")]
async fn status_line_counts_denoised_packets() {
    let dir = tempfile::tempdir().unwrap();
    let srv = denoise_server(dir.path()).await;
    let mut alice = client(srv.addr, "Alice").await;
    let mut bob = client(srv.addr, "Bob").await;
    alice.expect(MsgType::UserState).await;

    let sent = noise_frames(20);
    let last = sent.len() - 1;
    alice.take_floor().await;
    for (i, opus) in sent.iter().enumerate() {
        alice.tunnel(&voice::build_opus(0, 2 * i as u64, opus, i == last)).await;
    }
    for _ in &sent {
        bob.expect(MsgType::UdpTunnel).await;
    }
    let lines = srv.server.status_lines();
    let n: u64 = lines[0]
        .split("denoise_processed=")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("no denoise_processed in: {}", lines[0]));
    assert!(n >= 1, "denoise_processed={n} in: {}", lines[0]);
    srv.shutdown.cancel();
}
