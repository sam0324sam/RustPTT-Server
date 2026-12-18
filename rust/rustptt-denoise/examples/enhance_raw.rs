//! Runs a recording through the embedded DPDFNet enhancer alone (no Opus, no leveler), for
//! comparison with `tools/dpdfnet_file.py` (the onnxruntime reference) on the same input.
//!
//! Usage: enhance_raw IN.f32 OUT.f32
//!   IN/OUT are raw 16 kHz mono f32le. OUT is aligned with IN (the enhancer's delay is removed).

use rustptt_denoise::dpdfnet::{Enhancer, Net, DELAY, HOP};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (inp, outp) = (&args[0], &args[1]);
    let bytes = std::fs::read(inp)?;
    let mut pcm: Vec<f32> =
        bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
    let len = pcm.len();
    // Flush the delay and round up to whole hops.
    pcm.resize((len + DELAY).div_ceil(HOP) * HOP, 0.0);

    let mut enh = Enhancer::new(Net::shared()?);
    let mut out = vec![0f32; pcm.len()];
    for (i, o) in pcm.as_chunks::<HOP>().0.iter().zip(out.as_chunks_mut::<HOP>().0) {
        enh.process_hop(i, o)?;
    }
    let raw: Vec<u8> = out[DELAY..DELAY + len].iter().flat_map(|s| s.to_le_bytes()).collect();
    std::fs::write(outp, raw)?;
    Ok(())
}
