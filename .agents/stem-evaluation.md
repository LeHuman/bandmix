# Stem evaluation notes

Historical Spleeter prototype measurements and reproduction steps. These are observations from one fixture, not performance guarantees. See [Reactive visuals](../docs/reactive_visuals.md) for current behavior.

The native test harness measures Spleeter on one CPU thread and derives envelope cues from the estimated stem masks. The harness is built only for tests; no stem models are bundled. The initial live profile analyzed 256 spectral bins per frame to leave CPU headroom. It used float32 graphs because the smaller float16 export can produce non-finite output on some signals.

The model takes 512 spectrogram frames at 44.1 kHz with a 1024-sample hop, about 11.9 seconds for a normal unpadded chunk. The harness also tests 128 frames (about 3 seconds) padded to the same model input and compares the resulting cue envelopes. Shortening the input this way does not shrink the inference graph.

## Observations

The native release harness ran all four heads on one CPU thread with a 6.8-second MUSDB18 excerpt and reference stems. Warm 512-frame passes took 5.5–5.8 seconds with the CPU arena (901 MiB peak working set), or 6.3–6.8 seconds without it (312 MiB peak). Disabling the arena reduced memory but used more than half the 11.9-second window in wall time before accounting for continuous decoding or pitch analysis. Estimated energy correlated with reference envelopes at 0.98 for drums, 0.73 for bass, 0.94 for vocals, and 0.84 for other. No separate audio tracks were exported.

## Reproduce the prototype trial

1. Stage the four `.fp16.onnx` files (drums, bass, vocals, other) from revision `486643021f18a4d057d282fff1d11b89a30e9887` of [Best-Practice/spleeter-4stems-onnx](https://huggingface.co/Best-Practice/spleeter-4stems-onnx) in a scratch directory. The test verifies each file's size and SHA-256.
2. Set `BANDMIX_STEM_TRIAL_HEADS=4`, `BANDMIX_STEM_TRIAL_DIR` to that directory, and `BANDMIX_ONNX_RUNTIME` to a trusted CPU library. Set `BANDMIX_STEM_TRIAL_NO_ARENA=1` to also measure with the CPU arena disabled.
3. Optionally set `BANDMIX_STEM_TRIAL_FIXTURE` to a directory containing `mix.f32le`, `drums.f32le`, `bass.f32le`, `vocals.f32le`, and `other.f32le` as equal-length 44.1 kHz stereo PCM excerpts at most 12 seconds long. Without it, the harness uses synthetic PCM.

```sh
cargo test --locked --release reactive::stem_trial::cpu_stem_trial -- --ignored --exact --nocapture
```

## Limits and integration criteria

Envelope correlation against a reference stem measures cue timing and relative energy, not listening quality or instrument isolation in the output. The original integration criteria were bounded read-ahead and fallback on startup or seek without changing what is sent to the audio device.

The trial also flagged the distinction between the converted graphs' Apache-2.0 notices and the underlying Spleeter model terms. The [Spleeter paper](https://doi.org/10.21105/joss.02154) describes the weights as MIT; the upstream README names the code and does not independently clarify the weight terms. Keep this distinction when reviewing model or artifact changes.
