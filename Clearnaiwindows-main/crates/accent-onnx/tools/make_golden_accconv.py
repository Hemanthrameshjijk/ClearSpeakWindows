"""Golden fixtures for the Rust port of the acc_conv engine (`src/accconv/`).

Runs the REFERENCE engine (acc_conv `standalone_ac`, the Python package) hop by hop on a 16 kHz mono f32 file, in
live form (`stream_hop`), and writes every stage as raw little-endian f32 plus golden_accconv.json:

    ref.f32      noise-reference (clean) hop, 320 per hop
    mel80.f32    content-path mel frames, 2 x 80 per hop
    ppg.f32      content vector, 144 per hop
    emb.f32      voice code in use, 70 per hop
    gen.f32      raw generator output, 320 per hop (before energy transfer)
    out.f32      final output, 320 per hop (zeros on frozen hops)
    active.f32   1 when the hop ran the models, 0 when the freeze gate held it

    python -I tools/make_golden_accconv.py --ref-src <acc_conv>/src --models <acc_conv>/models/outbound \
        --input tests/golden/input16.f32 --out tests/golden_accconv

(-I is fine: the reference source directory is added to sys.path explicitly below.)
"""
import argparse, json, sys
from pathlib import Path

import numpy as np

ap = argparse.ArgumentParser()
ap.add_argument("--ref-src", required=True)
ap.add_argument("--models", required=True)
ap.add_argument("--input", required=True, help="16 kHz mono little-endian f32")
ap.add_argument("--out", required=True)
a = ap.parse_args()
sys.path.insert(0, a.ref_src)

import onnxruntime  # noqa: E402
from standalone_ac import AccentConverter  # noqa: E402
from standalone_ac.pipeline import quantize_int16  # noqa: E402

x = np.fromfile(a.input, dtype="<f4")
hop = AccentConverter.HOP
n = x.size // hop
x = x[: n * hop]
c = AccentConverter(a.models, trace=False)

stages = {k: [] for k in ("ref", "mel80", "ppg", "emb", "gen", "out", "active")}
for i in range(n):
    samples = np.clip(x[i * hop:(i + 1) * hop], -1.0, 1.0).astype(np.float32)
    ref = c.bvc.stream(samples)
    ref = np.clip(ref, -1.0, 1.0).astype(np.float32)
    stages["ref"].append(ref)
    # process_hop, stage by stage (same order and conditions as pipeline.AccentConverter.process_hop).
    if c.gate.update(samples, ref):
        c.hop_index += 1
        for k, size in (("mel80", 160), ("ppg", 144), ("emb", 70), ("gen", hop)):
            stages[k].append(np.zeros(size, np.float32))
        stages["out"].append(np.zeros(hop, np.float32))
        stages["active"].append(np.zeros(1, np.float32))
        continue
    src = quantize_int16(ref) if c.round_embedding_input else ref
    _, emb_in = c._embedding_input(src)
    if not c.skip_embedding_frames or (c.hop_index & 1) == 0 or c.gate.onset:
        c.cached_embedding = c.wav2emb.process(emb_in).reshape(1, -1)
        c.gate.onset = False
    mel = c.mel_frontend.process(samples)
    ppg = c.mel2ppg.process(mel)
    gen = c.ppg2wav.process(np.concatenate((ppg, c.cached_embedding), axis=1).astype(np.float32)).reshape(-1)
    out = c.energy_transfer.process(ref, gen)
    out = np.clip(out, -1.0, 1.0).astype(np.float32)
    c.hop_index += 1
    stages["mel80"].append(mel.reshape(-1))
    stages["ppg"].append(ppg.reshape(-1))
    stages["emb"].append(c.cached_embedding.reshape(-1))
    stages["gen"].append(gen)
    stages["out"].append(out)
    stages["active"].append(np.ones(1, np.float32))

# Cross-check: the stage-by-stage loop must equal the engine's own stream_hop.
c2 = AccentConverter(a.models, trace=False)
direct = np.concatenate([c2.stream_hop(x[i * hop:(i + 1) * hop]) for i in range(n)])
assert np.array_equal(direct, np.concatenate(stages["out"])), "stage loop diverged from stream_hop"

out = Path(a.out)
out.mkdir(parents=True, exist_ok=True)
x.astype("<f4").tofile(out / "input16.f32")
meta = {"hops": n, "hop": hop, "onnxruntime": onnxruntime.__version__, "numpy": np.__version__, "files": {}}
for k, v in stages.items():
    arr = np.concatenate(v).astype("<f4")
    arr.tofile(out / f"{k}.f32")
    meta["files"][k] = {"len": int(arr.size), "rms": float(np.sqrt(np.mean(arr.astype(np.float64) ** 2)))}
meta["active_hops"] = int(np.concatenate(stages["active"]).sum())
(out / "golden_accconv.json").write_text(json.dumps(meta, indent=1))
print(json.dumps(meta, indent=1))
