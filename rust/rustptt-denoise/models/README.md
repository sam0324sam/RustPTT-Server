# Bundled model

`dpdfnet_baseline.onnx` is the DPDFNet "baseline" streaming speech-enhancement model by
Ceva, Inc. It is embedded in the server binary by `src/dpdfnet.rs`.

| | |
| --- | --- |
| Source | https://huggingface.co/Ceva-IP/DPDFNet, file `onnx/baseline.onnx`, revision `dd6818d00f50c836fed43a6243ebe49116de5964` |
| SHA-256 | `371d26182aff0e1e0d31354e24c81f79cd57458f5a7dd003fc10a7ebf64255e0` |
| Paper | "DPDFNet", arXiv:2512.16420 |
| License | Apache License 2.0, see `LICENSE-DPDFNet` (from https://github.com/ceva-ip/DPDFNet) |

The file is unmodified. Model I/O, all fixed shapes, 16 kHz:

- input `spec` `[1,1,161,2]`: one STFT frame (320-sample Vorbis window, hop 160), real/imag
- input `state_in` `[38256]`: recurrent and normalisation state. The initial values come from
  the model metadata (`erb_norm_init`, `spec_norm_init`, zero elsewhere).
- output `spec_e` `[1,1,161,2]`, `state_out` `[38256]`
