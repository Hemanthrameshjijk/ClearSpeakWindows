//! Streaming PNC noise reference (acc_conv `bvc.py`): 480-sample Vorbis frames every 240 samples, a rescaled
//! log-power feature stack (4 frames x 120 compressed bins), the recurrent mask network, and the overlap-add queue
//! whose 400-sample prefill makes the clean hop trail the raw one. Its output only guides the converter (voice code,
//! freeze gate, loudness target); the content path still hears the input.

use super::stateful::StatefulModel;
use realfft::num_complex::Complex;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;

pub const FRAME: usize = 480;
pub const STEP: usize = 240;
pub const BINS: usize = 241;
const FEATURE_BINS: usize = 120;
const FEATURE_FRAMES: usize = 4;
pub const ACCENT_LATENCY: usize = 400;
const PCM_SCALE: f32 = 32768.0;
const PCM_MIN: f32 = -32768.0;
const PCM_MAX: f32 = 32767.0;
const LEVEL_FLOOR: f32 = 1e-6;
const STRENGTH_LIMIT: f32 = 99.999_992;
pub const MODEL_FILE: &str = "bvc_wb_inbound_7M_cmpr_2.ort";

/// Vorbis window: sin(pi/2 * sin(pi n / N)^2), in f64.
fn vorbis_window(n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| {
            let s = (std::f64::consts::PI * i as f64 / n as f64).sin();
            ((std::f64::consts::PI / 2.0) * s * s).sin() as f32
        })
        .collect()
}

/// 240 power bins -> 120: bins 0..60 pass through, 60..120 summed in pairs, 120..240 in fours.
pub fn compress_spectrum(v: &[f32]) -> Vec<f32> {
    assert_eq!(v.len(), 240);
    let mut out = Vec::with_capacity(FEATURE_BINS);
    out.extend_from_slice(&v[..60]);
    out.extend(v[60..120].chunks(2).map(|c| c[0] + c[1]));
    out.extend(v[120..240].chunks(4).map(|c| ((c[0] + c[1]) + c[2]) + c[3]));
    out
}

/// Inverse of `compress_spectrum`: each value repeated over its group.
pub fn expand_mask(m: &[f32]) -> Vec<f32> {
    assert_eq!(m.len(), FEATURE_BINS);
    let mut out = Vec::with_capacity(240);
    out.extend_from_slice(&m[..60]);
    for &v in &m[60..90] {
        out.extend([v, v]);
    }
    for &v in &m[90..120] {
        out.extend([v, v, v, v]);
    }
    out
}

/// Frame-energy tracker: the freeze test and the input rescale level, both on the raw int16-scale frame.
struct EnergyGate {
    en: f64,
    seed: f64,
    capacity: usize,
    freeze_low: f64,
    freeze_high: f64,
    frozen: bool,
    energy: f64,
    history: Vec<f64>,
    total: f64,
    write: usize,
}

impl EnergyGate {
    fn reset(&mut self) {
        self.frozen = false;
        self.energy = 0.0;
        self.history = vec![self.seed];
        self.total = self.seed;
        self.write = 0;
    }

    fn update(&mut self, frame: &[f32]) -> bool {
        self.energy = frame.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>() / frame.len() as f64;
        if !self.frozen {
            self.frozen = self.energy <= self.freeze_low;
            return self.frozen;
        }
        if self.energy < self.freeze_high {
            return true;
        }
        self.frozen = false;
        false
    }

    fn level(&mut self) -> f32 {
        if self.energy >= self.en {
            if self.history.len() < self.capacity {
                self.history.push(self.energy);
                self.total = self.energy + self.total;
            } else {
                // Full ring: overwrite from index 0 (the seed first) and re-sum in order.
                self.history[self.write] = self.energy;
                self.write = (self.write + 1) % self.capacity;
                self.total = self.history.iter().fold(0.0, |a, v| a + v);
            }
        }
        (self.total / self.history.len() as f64) as f32
    }
}

pub struct OutboundBvc {
    net: StatefulModel,
    window: Vec<f32>,
    log_floor: f32,
    rescale: bool,
    amplitude: f32,
    gate: EnergyGate,
    strength: f32,
    history: Vec<f32>,
    pending: Vec<f32>,
    ready: Vec<f32>,
    fft: Arc<dyn RealToComplex<f32>>,
    ifft: Arc<dyn ComplexToReal<f32>>,
}

impl OutboundBvc {
    pub fn load(dir: &Path, threads: usize, strength: f32) -> Result<Self, String> {
        let cfg: Value = serde_json::from_slice(&std::fs::read(dir.join("FrameProcessorCfg.json")).map_err(|e| format!("bvc config: {e}"))?)
            .map_err(|e| format!("bvc config: {e}"))?;
        let num = |v: &Value, k: &str| v.get(k).and_then(Value::as_f64).ok_or_else(|| format!("bvc config: '{k}' missing"));
        for (k, want) in [("workingSampleRate", 16000.0), ("step", STEP as f64), ("compressRate", 2.0), ("frameCount", FEATURE_FRAMES as f64)] {
            if num(&cfg, k)? != want {
                return Err(format!("bvc config: unsupported {k}"));
            }
        }
        if (num(&cfg, "workingFrameDuration")? * 16.0).round() as usize != FRAME {
            return Err("bvc config: unsupported frame size".into());
        }
        let on = |k: &str| cfg.get(k).and_then(Value::as_bool).unwrap_or(false);
        if ["smoothRmModify", "highFreqSmooth", "enableRmThreshold", "csdEnabled", "vadEnabled"].iter().any(|k| on(k)) {
            return Err("bvc config: optional mask post-processing is enabled".into());
        }
        let group_on = |g: &str, k: &str| cfg.get(g).and_then(|v| v.get(k)).and_then(Value::as_bool).unwrap_or(false);
        if group_on("volumeUp", "apply") || group_on("skipFrame", "skip") || group_on("energyThresholdCut", "enable") || group_on("clipFix", "apply") {
            return Err("bvc config: optional frame processing is enabled".into());
        }
        let scale = cfg.get("rescaleRange").ok_or("bvc config: rescaleRange missing")?;
        let pnc = cfg.get("pnc").ok_or("bvc config: pnc missing")?;
        let (low, high) = (num(pnc, "freezeLowEnThr")?, num(pnc, "freezeHighEnThr")?);
        if !(low > 0.0 && high > 0.0) || num(pnc, "halfLifeInSec").unwrap_or(-1.0) > 0.0 {
            return Err("bvc config: unsupported PNC freeze settings".into());
        }
        let ampl = num(scale, "ampl")? as f32;
        let gate = EnergyGate {
            en: num(scale, "en")? as f32 as f64,
            seed: (ampl * ampl) as f64,
            capacity: 16000 * 3 / STEP,
            freeze_low: low as f32 as f64,
            freeze_high: high as f32 as f64,
            frozen: false,
            energy: 0.0,
            history: Vec::new(),
            total: 0.0,
            write: 0,
        };
        let mut planner = RealFftPlanner::<f32>::new();
        let mut s = Self {
            net: StatefulModel::load(&dir.join(MODEL_FILE), threads, None)?,
            window: vorbis_window(FRAME),
            log_floor: num(&cfg, "lpsEps")? as f32,
            rescale: scale.get("rescale").and_then(Value::as_bool).unwrap_or(false),
            amplitude: ampl,
            gate,
            strength: strength.clamp(0.0, 100.0),
            history: Vec::new(),
            pending: Vec::new(),
            ready: Vec::new(),
            fft: planner.plan_fft_forward(FRAME),
            ifft: planner.plan_fft_inverse(FRAME),
        };
        s.reset();
        Ok(s)
    }

    pub fn reset(&mut self) {
        self.net.reset();
        self.history = vec![self.log_floor.ln(); (FEATURE_FRAMES - 1) * FEATURE_BINS];
        self.gate.reset();
        self.pending = vec![0.0; STEP];
        self.ready = vec![0.0; ACCENT_LATENCY];
    }

    /// One hop (any length) of [-1, 1] audio in; the same number of clean samples out, `ACCENT_LATENCY` late.
    pub fn stream(&mut self, hop: &[f32]) -> Result<Vec<f32>, String> {
        let pcm: Vec<f32> = hop.iter().map(|&x| (x.clamp(-1.0, 1.0) * PCM_SCALE).clamp(PCM_MIN, PCM_MAX)).collect();
        self.pending.extend_from_slice(&pcm);
        while self.pending.len() >= 2 * STEP {
            let frame: Vec<f32> = self.pending[..2 * STEP].to_vec();
            let synth = self.synthesize(&frame)?;
            let n = self.ready.len();
            self.ready.extend(std::iter::repeat_n(0.0, STEP));
            for (r, s) in self.ready[n + STEP - 2 * STEP..].iter_mut().zip(&synth) {
                *r += s;
            }
            self.pending.drain(..STEP);
        }
        if self.ready.len() < STEP + pcm.len() {
            return Err("noise reference: output queue underrun".into());
        }
        Ok(self.ready.drain(..pcm.len()).map(|v| v.clamp(PCM_MIN, PCM_MAX) / PCM_SCALE).collect())
    }

    fn synthesize(&mut self, pcm: &[f32]) -> Result<Vec<f32>, String> {
        let mut windowed: Vec<f32> = pcm.iter().zip(&self.window).map(|(x, w)| x * w).collect();
        let mut spec = self.fft.make_output_vec();
        self.fft.process(&mut windowed, &mut spec).map_err(|e| e.to_string())?;
        let mut mask = vec![0f32; BINS];
        if !self.gate.update(pcm) {
            let scale = self.rescale_factor();
            let feats = self.features(&spec, scale);
            let compact = self.net.process(&feats)?;
            for (m, v) in mask[1..241].iter_mut().zip(expand_mask(&compact)) {
                *m = v * v;
            }
        }
        if self.strength < STRENGTH_LIMIT {
            for m in mask.iter_mut() {
                *m = (self.strength / 100.0) * *m + (100.0 - self.strength) / 100.0;
            }
        }
        let mut filtered: Vec<Complex<f32>> = spec.iter().zip(&mask).map(|(c, m)| c * m).collect();
        // irfft ignores the imaginary parts of the DC and Nyquist bins, like numpy.
        filtered[0].im = 0.0;
        filtered[BINS - 1].im = 0.0;
        let mut time = self.ifft.make_output_vec();
        self.ifft.process(&mut filtered, &mut time).map_err(|e| e.to_string())?;
        Ok(time.iter().zip(&self.window).map(|(x, w)| (x / FRAME as f32) * w).collect())
    }

    fn rescale_factor(&mut self) -> f32 {
        if !self.rescale {
            return 1.0;
        }
        let level = self.gate.level();
        if level > LEVEL_FLOOR { self.amplitude / level.sqrt() } else { 1.0 }
    }

    fn features(&mut self, spec: &[Complex<f32>], scale: f32) -> Vec<f32> {
        let power: Vec<f32> = spec[1..241]
            .iter()
            .map(|c| {
                let m = ((c.re as f64).powi(2) + (c.im as f64).powi(2)).sqrt() as f32;
                let s = m * scale;
                s * s
            })
            .collect();
        let feats: Vec<f32> = compress_spectrum(&power).iter().map(|v| (self.log_floor + v).ln()).collect();
        let mut stack = self.history.clone();
        stack.extend_from_slice(&feats);
        self.history = stack[FEATURE_BINS..].to_vec();
        stack
    }

    pub fn take_busy(&mut self) -> std::time::Duration {
        self.net.take_busy()
    }
}
