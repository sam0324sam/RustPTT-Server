//! Single-thread DPDFNet inference benchmark on the machine it runs on. Prints µs per 10 ms hop
//! and the real-time factor.
//!
//! Usage: dpdfnet_bench [FRAMES] [MODEL.onnx ...]
//!
//! Always measures the embedded model through [`Enhancer`] (window, FFTs and inference: the
//! server's whole per-hop cost). Each extra ONNX file is measured on inference alone and fed the
//! same deterministic pseudo-random spectra as `tools/dpdfnet_ref.py`, which runs it through
//! onnxruntime; matching checksums show tract computes the same thing.

use std::collections::HashMap;
use std::time::Instant;

use rustptt_denoise::dpdfnet::{Enhancer, Net, HOP};
use tract_onnx::prelude::*;

// Same allocator as the static musl server binary; musl's own malloc halves tract throughput.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Every model here advances 10 ms per inference.
const HOP_MS: f64 = 10.0;
const WARMUP: usize = 50;

/// xorshift32, mirrored in tools/dpdfnet_ref.py.
struct Rng(u32);

impl Rng {
    fn next_f32(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        (self.0 >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0
    }
}

fn report(name: &str, frames: usize, secs: f64) {
    let us = secs / frames as f64 * 1e6;
    println!(
        "{name:<28} {us:>8.0} us/hop  RTF {:.3}  (1 core handles ~{:.1} speakers)",
        us / (HOP_MS * 1000.0),
        HOP_MS * 1000.0 / us
    );
}

fn bench_embedded(frames: usize) -> Result<(), String> {
    let t = Instant::now();
    let net = Net::shared()?;
    let load_ms = t.elapsed().as_secs_f64() * 1e3;
    let mut enh = Enhancer::new(net);
    let mut rng = Rng(1);
    let noisy: Vec<f32> = (0..HOP).map(|_| rng.next_f32() * 0.1).collect();
    let mut out = vec![0f32; HOP];
    for _ in 0..WARMUP {
        enh.process_hop(&noisy, &mut out)?;
    }
    let t = Instant::now();
    for _ in 0..frames {
        enh.process_hop(&noisy, &mut out)?;
    }
    report("embedded baseline (16k)", frames, t.elapsed().as_secs_f64());
    println!("{:<28} load {load_ms:.0} ms  (window + rfft + model + irfft)", "");
    Ok(())
}

fn meta_floats(meta: &HashMap<String, String>, key: &str) -> TractResult<Vec<f32>> {
    meta.get(key)
        .ok_or_else(|| TractError::msg(format!("missing metadata {key}")))?
        .split(',')
        .map(|v| v.trim().parse::<f32>().map_err(|e| TractError::msg(format!("{key}: {e}"))))
        .collect()
}

fn meta_usize(meta: &HashMap<String, String>, key: &str) -> TractResult<usize> {
    meta.get(key)
        .ok_or_else(|| TractError::msg(format!("missing metadata {key}")))?
        .parse()
        .map_err(|e| TractError::msg(format!("{key}: {e}")))
}

fn bench_onnx(path: &str, frames: usize) -> TractResult<()> {
    let onnx = tract_onnx::onnx();
    let proto = onnx.proto_model_for_path(path)?;
    let meta: HashMap<String, String> =
        proto.metadata_props.iter().map(|p| (p.key.clone(), p.value.clone())).collect();
    let bins = meta_usize(&meta, "freq_bins")?;
    let state_size = meta_usize(&meta, "state_size")?;
    let erb = meta_floats(&meta, "erb_norm_init")?;
    let spec = meta_floats(&meta, "spec_norm_init")?;

    let t = Instant::now();
    let model = onnx.model_for_proto_model(&proto)?.into_optimized()?.into_runnable()?;
    let load_ms = t.elapsed().as_secs_f64() * 1e3;

    let mut state = vec![0f32; state_size];
    state[..erb.len()].copy_from_slice(&erb);
    state[erb.len()..erb.len() + spec.len()].copy_from_slice(&spec);
    let mut state: Tensor = tract_ndarray::Array1::from_vec(state).into();

    // Checksum pass: deterministic spectra, compared against onnxruntime by tools/dpdfnet_ref.py.
    let mut rng = Rng(1);
    let mut checksum = 0f64;
    let mut last = Tensor::default();
    for _ in 0..WARMUP {
        let input: Tensor =
            tract_ndarray::Array4::from_shape_fn((1, 1, bins, 2), |_| rng.next_f32()).into();
        let mut out = model.run(tvec!(input.into_tvalue(), state.into_tvalue()))?;
        state = out.remove(1).into_tensor();
        last = out.remove(0).into_tensor();
        checksum += last.as_slice::<f32>()?.iter().map(|v| v.abs() as f64).sum::<f64>();
    }
    let first: Vec<f32> = last.as_slice::<f32>()?.iter().take(3).copied().collect();

    let input: Tensor =
        tract_ndarray::Array4::from_shape_fn((1, 1, bins, 2), |_| rng.next_f32()).into();
    let t = Instant::now();
    for _ in 0..frames {
        let mut out = model.run(tvec!(input.clone().into_tvalue(), state.into_tvalue()))?;
        state = out.remove(1).into_tensor();
    }
    let name = std::path::Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or(path);
    report(&format!("{name} ({}k)", meta_usize(&meta, "sample_rate")? / 1000), frames,
        t.elapsed().as_secs_f64());
    println!("{:<28} load {load_ms:.0} ms  checksum {checksum:.4}  last[..3] {first:?}", "");
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let frames: usize = args.next().map(|s| s.parse()).transpose()?.unwrap_or(2000);
    println!("frames={frames} (each = 10 ms of audio), single thread");
    bench_embedded(frames)?;
    for path in args {
        if let Err(e) = bench_onnx(&path, frames) {
            println!("{path}: FAILED: {e:?}");
        }
    }
    Ok(())
}
