//! DPDFNet "baseline" streaming speech enhancement (Ceva, Apache-2.0, see `models/README.md`),
//! run through tract. 16 kHz, one inference per 10 ms hop.
//!
//! Framing mirrors the official streaming code: a 320-sample Vorbis window over the previous and
//! the current 160-sample hop, `rfft` -> model -> `irfft`, the same window again, and 50 %
//! overlap-add (the squared Vorbis window sums to 1 at this overlap). The output lags the input by
//! two hops (20 ms): one for the overlap-add, one inside the model.

use std::sync::{Arc, Mutex};

use realfft::num_complex::Complex32;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use tract_onnx::prelude::*;

/// Sample rate the model works at.
pub const SAMPLE_RATE: usize = 16_000;
/// Samples consumed and produced per [`Enhancer::process_hop`] call (10 ms).
pub const HOP: usize = 160;
/// Output delay of [`Enhancer`] in samples.
pub const DELAY: usize = 2 * HOP;
const WIN: usize = 2 * HOP;
const BINS: usize = WIN / 2 + 1;

const MODEL_ONNX: &[u8] = include_bytes!("../models/dpdfnet_baseline.onnx");

type Plan = TypedRunnableModel<TypedModel>;

/// The loaded, optimised graph plus the model's initial recurrent state. Shared by all speakers.
pub struct Net {
    plan: Plan,
    init_state: Tensor,
    window: Vec<f32>,
}

impl std::fmt::Debug for Net {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Net").field("state_len", &self.init_state.len()).finish()
    }
}

fn meta<'a>(props: &'a [(String, String)], key: &str) -> Result<&'a str, String> {
    props
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .ok_or_else(|| format!("DPDFNet model has no metadata `{key}`"))
}

fn meta_usize(props: &[(String, String)], key: &str) -> Result<usize, String> {
    meta(props, key)?.trim().parse().map_err(|e| format!("DPDFNet metadata `{key}`: {e}"))
}

fn meta_floats(props: &[(String, String)], key: &str) -> Result<Vec<f32>, String> {
    meta(props, key)?
        .split(',')
        .map(|v| v.trim().parse::<f32>().map_err(|e| format!("DPDFNet metadata `{key}`: {e}")))
        .collect()
}

impl Net {
    /// Parses and optimises the embedded model. Use [`Net::shared`] instead: one copy serves every
    /// speaker and worker thread.
    fn load() -> Result<Self, String> {
        let onnx = tract_onnx::onnx();
        let proto = onnx
            .proto_model_for_read(&mut &MODEL_ONNX[..])
            .map_err(|e| format!("DPDFNet model parse failed: {e}"))?;
        let props: Vec<(String, String)> =
            proto.metadata_props.iter().map(|p| (p.key.clone(), p.value.clone())).collect();

        // The framing below is hard-wired; refuse a model that expects anything else.
        let expect = [
            ("sample_rate", SAMPLE_RATE),
            ("hop_length", HOP),
            ("window_length", WIN),
            ("freq_bins", BINS),
        ];
        for (key, want) in expect {
            let got = meta_usize(&props, key)?;
            if got != want {
                return Err(format!("DPDFNet metadata `{key}` = {got}, expected {want}"));
            }
        }
        let state_size = meta_usize(&props, "state_size")?;
        let erb = meta_floats(&props, "erb_norm_init")?;
        let spec = meta_floats(&props, "spec_norm_init")?;
        if erb.len() + spec.len() > state_size {
            return Err("DPDFNet normalisation init larger than its state".into());
        }
        let mut state = vec![0f32; state_size];
        state[..erb.len()].copy_from_slice(&erb);
        state[erb.len()..erb.len() + spec.len()].copy_from_slice(&spec);

        let plan = onnx
            .model_for_proto_model(&proto)
            .and_then(|m| m.into_optimized())
            .and_then(|m| m.into_runnable())
            .map_err(|e| format!("DPDFNet model load failed: {e}"))?;

        let window = (0..WIN)
            .map(|n| {
                let s = (std::f64::consts::PI * (n as f64 + 0.5) / WIN as f64).sin();
                (0.5 * std::f64::consts::PI * s * s).sin() as f32
            })
            .collect();

        Ok(Self { plan, init_state: tract_ndarray::Array1::from_vec(state).into(), window })
    }

    /// The process-wide model, loaded on first use.
    pub fn shared() -> Result<Arc<Self>, String> {
        static NET: Mutex<Option<Arc<Net>>> = Mutex::new(None);
        let mut slot = NET.lock().map_err(|_| "DPDFNet model mutex poisoned".to_string())?;
        if let Some(net) = slot.as_ref() {
            return Ok(Arc::clone(net));
        }
        let net = Arc::new(Self::load()?);
        *slot = Some(Arc::clone(&net));
        Ok(net)
    }
}

// `SpeakerDenoiseState` is `unsafe impl Send` for its raw Opus pointers; make sure that does not
// hide anything here. (tract's `SimpleState` is not `Send`, so each call uses `plan.run`.)
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Net>();
    assert_send_sync::<Enhancer>();
};

/// One stream's enhancer state. 10 ms in, 10 ms out, [`DELAY`] samples behind.
pub struct Enhancer {
    net: Arc<Net>,
    state: Tensor,
    prev: [f32; HOP],
    ola: [f32; HOP],
    fwd: Arc<dyn RealToComplex<f32>>,
    inv: Arc<dyn ComplexToReal<f32>>,
    frame: Vec<f32>,
    spec: Vec<Complex32>,
    model_in: Vec<f32>,
}

impl Enhancer {
    pub fn new(net: Arc<Net>) -> Self {
        let mut planner = RealFftPlanner::<f32>::new();
        let fwd = planner.plan_fft_forward(WIN);
        let inv = planner.plan_fft_inverse(WIN);
        Self {
            state: net.init_state.clone(),
            net,
            prev: [0.0; HOP],
            ola: [0.0; HOP],
            frame: fwd.make_input_vec(),
            spec: fwd.make_output_vec(),
            fwd,
            inv,
            model_in: vec![0.0; BINS * 2],
        }
    }

    /// Back to the freshly loaded state: no memory of earlier audio.
    pub fn reset(&mut self) {
        self.state.clone_from(&self.net.init_state);
        self.prev = [0.0; HOP];
        self.ola = [0.0; HOP];
    }

    /// Enhances one hop. `input` and `output` must both be [`HOP`] samples long.
    pub fn process_hop(&mut self, input: &[f32], output: &mut [f32]) -> Result<(), String> {
        if input.len() != HOP || output.len() != HOP {
            return Err(format!("DPDFNet hop must be {HOP} samples"));
        }
        let w = &self.net.window;
        for i in 0..HOP {
            self.frame[i] = self.prev[i] * w[i];
            self.frame[HOP + i] = input[i] * w[HOP + i];
        }
        self.prev.copy_from_slice(input);
        self.fwd
            .process(&mut self.frame, &mut self.spec)
            .map_err(|e| format!("DPDFNet rfft: {e}"))?;
        for (dst, c) in self.model_in.as_chunks_mut::<2>().0.iter_mut().zip(&self.spec) {
            dst[0] = c.re;
            dst[1] = c.im;
        }

        let spec_in = Tensor::from_shape(&[1, 1, BINS, 2], &self.model_in)
            .map_err(|e| format!("DPDFNet input: {e}"))?;
        let state_in = std::mem::take(&mut self.state);
        // The state tensor was moved into the call; on failure start over from the initial state.
        let mut out = match self.net.plan.run(tvec!(spec_in.into_tvalue(), state_in.into_tvalue()))
        {
            Ok(out) if out.len() == 2 => out,
            Ok(_) => {
                self.reset();
                return Err("DPDFNet returned an unexpected number of outputs".into());
            }
            Err(e) => {
                self.reset();
                return Err(format!("DPDFNet inference: {e}"));
            }
        };
        self.state = out.remove(1).into_tensor();
        let spec_e = out.remove(0);
        let spec_e = spec_e.as_slice::<f32>().map_err(|e| format!("DPDFNet output: {e}"))?;
        if spec_e.len() != BINS * 2 {
            return Err("DPDFNet output has the wrong size".into());
        }
        for (c, ri) in self.spec.iter_mut().zip(spec_e.as_chunks::<2>().0) {
            *c = Complex32::new(ri[0], ri[1]);
        }
        // A real signal's DC and Nyquist bins are real; irfft ignores their imaginary parts.
        self.spec[0].im = 0.0;
        self.spec[BINS - 1].im = 0.0;
        self.inv
            .process(&mut self.spec, &mut self.frame)
            .map_err(|e| format!("DPDFNet irfft: {e}"))?;

        let scale = 1.0 / WIN as f32;
        for i in 0..HOP {
            output[i] = self.ola[i] + self.frame[i] * scale * w[i];
            self.ola[i] = self.frame[HOP + i] * scale * w[HOP + i];
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Analysis and synthesis both apply the window, so 50 % overlap-add only reconstructs the
    /// signal if the squared window sums to 1 across overlapping halves.
    #[test]
    fn squared_window_overlap_sums_to_one() {
        let net = Net::shared().expect("model");
        let w = &net.window;
        for i in 0..HOP {
            let sum = w[i] * w[i] + w[HOP + i] * w[HOP + i];
            assert!((sum - 1.0).abs() < 1e-6, "window^2 overlap sum at {i} = {sum}");
        }
    }
}
