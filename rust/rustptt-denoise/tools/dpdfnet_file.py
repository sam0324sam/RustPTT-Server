"""Enhances a raw mono f32le file with a DPDFNet streaming ONNX model, frame by frame exactly
like the official streaming code (Vorbis window, 50% overlap, one 10 ms hop per inference).

Usage: python dpdfnet_file.py MODEL.onnx IN.f32 OUT.f32
IN must already be at the model's sample rate (16 kHz for baseline, 48 kHz for *_48khz_hr).
OUT is aligned with IN (the one-hop algorithmic delay is removed).
"""
import sys
import time

import numpy as np
import onnx
import onnxruntime as ort


def main():
    model_path, in_path, out_path = sys.argv[1:4]
    meta = {p.key: p.value for p in onnx.load(model_path).metadata_props}
    win = int(meta["window_length"])
    hop = int(meta["hop_length"])
    erb = [float(x) for x in meta["erb_norm_init"].split(",")]
    spec = [float(x) for x in meta["spec_norm_init"].split(",")]
    state = np.zeros(int(meta["state_size"]), np.float32)
    state[: len(erb)] = erb
    state[len(erb): len(erb) + len(spec)] = spec

    n = np.arange(win)
    window = np.sin(0.5 * np.pi * np.sin(np.pi * (n + 0.5) / win) ** 2).astype(np.float32)

    so = ort.SessionOptions()
    so.intra_op_num_threads = 1
    sess = ort.InferenceSession(model_path, so, providers=["CPUExecutionProvider"])

    x = np.fromfile(in_path, dtype="<f4")
    # Pad one hop in front (causal start) and enough at the end to flush the last window.
    padded = np.concatenate([np.zeros(hop, np.float32), x, np.zeros(win, np.float32)])
    out = np.zeros(len(padded) + win, np.float32)
    t0 = time.perf_counter()
    frames = 0
    for start in range(0, len(padded) - win + 1, hop):
        frame = padded[start: start + win] * window
        s = np.fft.rfft(frame)
        spec_in = np.stack([s.real, s.imag], axis=-1).astype(np.float32)[None, None]
        spec_out, state = sess.run(None, {"spec": spec_in, "state_in": state})
        ri = spec_out[0, 0]
        y = np.fft.irfft(ri[:, 0] + 1j * ri[:, 1], n=win).astype(np.float32) * window
        out[start: start + win] += y
        frames += 1
    secs = time.perf_counter() - t0
    # Drop the padded hop plus the model's one-hop delay so OUT lines up with IN.
    aligned = out[2 * hop: 2 * hop + len(x)]
    aligned.astype("<f4").tofile(out_path)
    rtf = secs / (frames * hop / int(meta["sample_rate"]))
    print(f"{in_path}: {frames} hops, RTF {rtf:.3f} (onnxruntime, 1 thread, incl. Python overhead)")


if __name__ == "__main__":
    main()
