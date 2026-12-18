"""onnxruntime reference for examples/dpdfnet_bench.rs: same inputs, prints the same checksum.

Usage: python dpdfnet_ref.py MODEL.onnx [...]
"""
import sys

import numpy as np
import onnx
import onnxruntime as ort

WARMUP = 50


class Rng:
    """xorshift32, mirrored in examples/dpdfnet_bench.rs."""

    def __init__(self, seed):
        self.s = seed

    def next_f32(self):
        s = self.s
        s ^= (s << 13) & 0xFFFFFFFF
        s ^= s >> 17
        s ^= (s << 5) & 0xFFFFFFFF
        self.s = s
        return np.float32((s >> 8) / float(1 << 24) * 2.0 - 1.0)


def main():
    for path in sys.argv[1:]:
        meta = {p.key: p.value for p in onnx.load(path).metadata_props}
        bins = int(meta["freq_bins"])
        erb = [float(x) for x in meta["erb_norm_init"].split(",")]
        spec = [float(x) for x in meta["spec_norm_init"].split(",")]
        state = np.zeros(int(meta["state_size"]), np.float32)
        state[: len(erb)] = erb
        state[len(erb): len(erb) + len(spec)] = spec

        so = ort.SessionOptions()
        so.intra_op_num_threads = 1
        sess = ort.InferenceSession(path, so, providers=["CPUExecutionProvider"])
        rng = Rng(1)
        checksum = 0.0
        for _ in range(WARMUP):
            x = np.array([rng.next_f32() for _ in range(bins * 2)], np.float32).reshape(1, 1, bins, 2)
            y, state = sess.run(None, {"spec": x, "state_in": state})
            checksum += float(np.abs(y).astype(np.float64).sum())
        print(f"{path}: checksum {checksum:.4f}  last[..3] {y.reshape(-1)[:3].tolist()}")


if __name__ == "__main__":
    main()
