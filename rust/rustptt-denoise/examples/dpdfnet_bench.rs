//! Single-thread inference benchmark: DeepFilterNet3 (current) vs DPDFNet ONNX models, all
//! through tract, on the machine it runs on. Prints µs per 10 ms hop and the real-time factor.
//!
//! Usage: dpdfnet_bench [FRAMES] [MODEL.onnx ...]
//!
//! Each DPDFNet model is fed the same deterministic pseudo-random spectra as
//! `tools/dpdfnet_ref.py`, which runs them through onnxruntime; matching checksums show tract
//! computes the same thing.

use std::collections::HashMap;
use std::time::Instant;

use df::tract::{DfParams, DfTract, RuntimeParams};
use ndarray::{Array2, Array4};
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

fn bench_dfn3(frames: usize) -> TractResult<()> {
    // Thresholds that always run both decoder stages: the cost while someone is talking. With
    // defaults, pure noise is detected and both decoders are skipped, which flatters DFN3.
    let r_params = RuntimeParams::default_with_ch(1).with_thresholds(-1000.0, 1000.0, 1000.0);
    let mut df = DfTract::new(DfParams::default(), &r_params)?;
    let hop = df.hop_size;
    let mut rng = Rng(1);
    let noisy = Array2::from_shape_fn((1, hop), |_| rng.next_f32() * 0.1);
    let mut enh = Array2::<f32>::zeros((1, hop));
    for _ in 0..WARMUP {
        df.process(noisy.view(), enh.view_mut())?;
    }
    let t = Instant::now();
    for _ in 0..frames {
        df.process(noisy.view(), enh.view_mut())?;
    }
    report("DeepFilterNet3 (48k, full)", frames, t.elapsed().as_secs_f64());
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

fn bench_dpdfnet(path: &str, frames: usize) -> TractResult<()> {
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
        let input: Tensor = Array4::from_shape_fn((1, 1, bins, 2), |_| rng.next_f32()).into();
        let mut out = model.run(tvec!(input.into_tvalue(), state.into_tvalue()))?;
        state = out.remove(1).into_tensor();
        last = out.remove(0).into_tensor();
        checksum += last.as_slice::<f32>()?.iter().map(|v| v.abs() as f64).sum::<f64>();
    }
    let first: Vec<f32> = last.as_slice::<f32>()?.iter().take(3).copied().collect();

    let input: Tensor = Array4::from_shape_fn((1, 1, bins, 2), |_| rng.next_f32()).into();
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

fn main() -> TractResult<()> {
    let mut args = std::env::args().skip(1);
    let frames: usize = args.next().map(|s| s.parse()).transpose()?.unwrap_or(2000);
    println!("frames={frames} (each = 10 ms of audio), single thread");
    bench_dfn3(frames)?;
    for path in args {
        if let Err(e) = bench_dpdfnet(&path, frames) {
            println!("{path}: FAILED: {e:?}");
        }
    }
    Ok(())
}
