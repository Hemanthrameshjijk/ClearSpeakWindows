# Accent conversion (Indian -> American English), acc_conv engine

Crate `crates/accent-onnx`, module `accconv`: a Rust port of the acc_conv reference engine (`standalone_ac`, Python),
checked stage by stage against fixtures it produced. **The output keeps the agent's own voice**; only the
pronunciation changes. There is no voice to choose: the Accent voice list, Auto voice (male / female detection) and
My voice are not in this build (`ui_logic::VOICE_AUTO_OFFERED` / `VOICE_CHOICE_OFFERED` are `false`).

The previous engine (`best_v6dmel` converter + causal HiFi-GAN, ten American voices) is kept on the branch
`release/accent-v6dmel-2026-12-02`.

## How it converts

```
320-sample hop (20 ms, 16 kHz) ─┬─► 80-mel ─► mel2ppg (16 Conformers) ─► 144 "which sound" values ─┐
                                └─► noise reference (bvc) ─► 160-mel ^0.66 ─► wav2emb ─► 70 voice ───┤ (every 2nd hop)
                                                                                                     ▼
                                       ppg2wav [144 | 70] ─► 320 samples ─► energy transfer ─► out
```

- `mel2ppg` keeps WHICH speech sound was made and drops HOW it was pronounced; `ppg2wav` was trained only on
  target-accent speech, so it says every sound the American way. The voice code (`wav2emb`) is measured live from
  the speaker, so the voice stays theirs. One hop in gives one hop out: rhythm and stress are not changed.
- The noise reference only guides the voice code, the freeze gate and the loudness; the content path hears the
  audio the app gives it, which is already BVC-cleaned (Accent sits after BVC in the mic chain).
- Freeze gate: after 15 hops (300 ms) below about -62 dBFS the networks are skipped and silence is output.

## Where it sits

```
mic -> echo cancel -> boost -> BVC (Hush/...) -> ACCENT -> auto-gain -> studio -> limiter -> virtual mic
```

The model never runs on the 10 ms mic thread: the stage pushes frames into a ring, a worker thread does
48k->16k (`CausalDownsampler3x`) -> input leveler -> `AccentStream` (acc_conv, 20 ms pushes) -> 16k->48k
(`CausalUpsampler3x`), and the mic thread pulls 480 samples per frame through a jitter buffer (80 ms to start, grows
after an underrun). Safety net unchanged: worker RTF > 0.97 for 5 s or a stall -> crossfade to the BVC-only signal,
"Accent paused - CPU too slow"; back once RTF < 0.90 for 3 s.

## Verification

`cargo test -p accent-onnx --release` with `ACCENT_MODELS_DIR` pointing at the model folder (tests skip without it).

`tests/golden_accconv.rs` runs the 5 s speech clip (`tests/golden/input16.f32`) hop by hop and compares every
stage with the Python reference (`tools/make_golden_accconv.py`, ONNX Runtime 1.27), measured 2 Dec 2026:

| stage | max abs diff | RMS diff / signal RMS |
|---|---|---|
| noise reference | 7.0e-7 | 1.7e-6 |
| 80-mel frames | 3.5e-5 | 2.1e-7 |
| content (144) | 1.3e-3 | 1.4e-4 |
| voice code (70) | 3.5e-3 | 1.6e-4 |
| generator | 3.4e-3 | 1.6e-3 |
| final output | 6.2e-3 | 2.2e-3 (-53 dB) |

For scale: the Python reference itself, run on the shipped ONNX Runtime 1.19.2 instead of 1.27, differs from its
1.27 output by RMS 8.5e-5 (signal RMS 0.056); the Rust port differs by 1.25e-4.

## Speed and delay (this PC: i7-10850H, 12 logical cores, release build)

`tests/pipeline.rs` (whole `AccentStage` + worker fed 10 ms frames at wall-clock pace, 6.5 s):

| ORT threads | worker RTF | underruns | added delay |
|---:|---:|---:|---|
| 1 | 0.48 | 0 | ~320 ms (converter ~200 + pipeline 110-120 measured) |
| 2 | 0.46 | 0 | same |

So the default is 1 thread (`accent_threads_for_cores`); the CPU-limit setting can ask for more. The previous engine
needed 2 threads and added ~530 ms.

## Packaging

The bundle is the acc_conv `outbound` model folder (~92 MB, 7 files with `bvc/`), listed in
`accent_onnx::BUNDLE_FILES`. It ships as `app_models/` next to the exe (`app/installer.nsi`,
`app/installer/build-msi.ps1`; put the files in `app/assets/app_models/` first, it is git-ignored) and is copied to
`%LOCALAPPDATA%\ClearSpeak\app_models` the first time Accent is switched on. ONNX Runtime stays at the shipped 1.19.2
(it loads these `.ort` files).

## Not done

- Rhythm / stress conversion (needs seconds of look-ahead).
- 24 kHz output (the models are 16 kHz).
- Licence and origin of the acc_conv model files must be confirmed before this build is shipped to customers.
