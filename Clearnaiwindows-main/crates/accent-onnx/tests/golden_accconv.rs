//! The Rust acc_conv engine against fixtures from the Python reference (`tools/make_golden_accconv.py`, ORT 1.27):
//! every stage of every hop of the 5 s speech clip. Needs the models (`ACCENT_MODELS_DIR`, or `app_models` found
//! by `find_models_dir`); skips with a message without them.
//!
//! Tolerances: the frontends and the noise reference are plain DSP (float noise only); the networks are recurrent,
//! so tiny differences (f32 FFT and matmul order, ORT 1.19 vs 1.27 kernels) grow a little over 250 hops. The
//! reference itself differs from ORT 1.19.2 by RMS 8.5e-5 on the final output (signal RMS 0.056).

use accent_onnx::accconv::AccConv;
use accent_onnx::{find_models_dir, init_runtime};
use std::path::{Path, PathBuf};

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")
}

fn f32_file(p: &Path) -> Vec<f32> {
    std::fs::read(p).unwrap().chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

fn dll() -> PathBuf {
    std::env::var("ORT_DLL").map(PathBuf::from).unwrap_or_else(|_| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../app/assets/onnxruntime.dll"))
}

struct Cmp {
    max: f32,
    rms: f32,
    sig: f32,
}

fn cmp(a: &[f32], b: &[f32]) -> Cmp {
    assert_eq!(a.len(), b.len());
    let n = a.len() as f64;
    let max = a.iter().zip(b).fold(0f32, |m, (x, y)| m.max((x - y).abs()));
    let rms = (a.iter().zip(b).map(|(x, y)| ((x - y) as f64).powi(2)).sum::<f64>() / n).sqrt() as f32;
    let sig = (b.iter().map(|y| (*y as f64).powi(2)).sum::<f64>() / n).sqrt() as f32;
    Cmp { max, rms, sig }
}

#[test]
fn rust_engine_matches_the_python_reference() {
    let Some(models) = find_models_dir() else {
        eprintln!("SKIPPED: model bundle not found (set ACCENT_MODELS_DIR to an acc_conv outbound folder)");
        return;
    };
    init_runtime(&dll()).unwrap();
    let g = dir().join("golden_accconv");
    let x = f32_file(&dir().join("golden/input16.f32"));
    let mut eng = AccConv::load(&models, 1).unwrap();
    let mut got: [Vec<f32>; 6] = Default::default();
    let mut active = Vec::new();
    for hop in x.chunks_exact(320) {
        let (out, tr) = eng.stream_hop_traced(hop).unwrap();
        match tr {
            Some(t) => {
                got[0].extend(t.reference);
                got[1].extend(t.mel80);
                got[2].extend(t.ppg);
                got[3].extend(t.emb);
                got[4].extend(t.generated);
                active.push(1.0);
            }
            None => {
                got[0].extend(vec![f32::NAN; 320]);
                active.push(0.0);
            }
        }
        got[5].extend(out);
    }
    assert_eq!(active, f32_file(&g.join("active.f32")), "the freeze gate decided differently");
    // (stage, max abs limit, rms limit relative to the stage's signal rms)
    let checks = [("ref", 1e-5, 1e-4), ("mel80", 2e-3, 1e-4), ("ppg", 2e-2, 5e-3), ("emb", 5e-2, 5e-3), ("gen", 5e-2, 2e-2), ("out", 5e-2, 2e-2)];
    let mut failed = Vec::new();
    for (i, (name, max_lim, rel_lim)) in checks.iter().enumerate() {
        let c = cmp(&got[i], &f32_file(&g.join(format!("{name}.f32"))));
        let rel = c.rms / c.sig.max(1e-12);
        eprintln!("{name:6}: max {:.2e}  rms {:.2e}  signal rms {:.3e}  relative {:.2e}", c.max, c.rms, c.sig, rel);
        if !(c.max <= *max_lim as f32 && rel <= *rel_lim as f32) {
            failed.push(*name);
        }
    }
    assert!(failed.is_empty(), "stages off the reference: {failed:?}");
}

#[test]
fn silence_freezes_and_speech_wakes_it() {
    let Some(models) = find_models_dir() else {
        eprintln!("SKIPPED: model bundle not found");
        return;
    };
    init_runtime(&dll()).unwrap();
    let mut eng = AccConv::load(&models, 1).unwrap();
    let mut frozen = 0;
    for _ in 0..40 {
        let (out, tr) = eng.stream_hop_traced(&[0.0; 320]).unwrap();
        if tr.is_none() {
            frozen += 1;
            assert!(out.iter().all(|v| *v == 0.0), "a frozen hop is silence");
        }
    }
    assert!(frozen >= 20, "40 silent hops: only {frozen} frozen (gate needs 15 quiet hops)");
    let speech = f32_file(&dir().join("golden/input16.f32"));
    let mut woke = false;
    for hop in speech[..16000].chunks_exact(320) {
        woke |= eng.stream_hop_traced(hop).unwrap().1.is_some();
    }
    assert!(woke, "speech after silence must wake the models");
}
