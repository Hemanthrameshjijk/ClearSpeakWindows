//! The acc_conv accent engine: a Rust port of the reference `standalone_ac` (Python, `pipeline.py` and friends),
//! checked against fixtures the reference produced (`tests/golden_accconv.rs`, `tools/make_golden_accconv.py`).
//!
//! Speech is split into WHAT was said and WHO said it, then spoken again:
//! ```text
//!  320-sample hop (20 ms, 16 kHz) ──┬─► 80-mel ─► mel2ppg (16 Conformers) ─► 144 content values ─┐
//!                                   └─► noise reference (bvc) ─► 160-mel ^0.66 ─► wav2emb ─► 70 ──┤ (every 2nd hop)
//!                                                                                                 ▼
//!                                       ppg2wav [144 | 70] ─► 320 samples ─► energy transfer ─► out
//! ```
//! The output is always the speaker's own voice (the voice code is measured live); only the pronunciation changes.
//! One hop in gives one hop out, so timing is kept; the converter itself adds about 200 ms.

pub mod bvc;
pub mod frontend;
pub mod stateful;

use crate::ort_util::{make_session, run, view, Feed};
use frontend::{MelConfig, StreamingMel};
use ort::session::Session;
use serde_json::Value;
use stateful::StatefulModel;
use std::borrow::Cow;
use std::collections::VecDeque;
use std::path::Path;
use std::time::{Duration, Instant};

pub const SAMPLE_RATE: usize = 16_000;
pub const HOP: usize = 320;
const PPG_DIM: usize = 144;
const EMB_DIM: usize = 70;
/// Delay the converter adds, measured on speech by envelope cross-correlation (reference ARCHITECTURE.md 4.5).
pub const MODEL_DELAY_MS: f32 = 200.0;

/// Model files of an acc_conv `outbound` folder, relative to it.
pub const MODEL_FILES: [&str; 7] = [
    "FrameProcessorCfg.json",
    "mel2ppg.ort",
    "mel2ppg_first.ort",
    "wav2emb.ort",
    "ppg2wav.ort",
    "bvc/FrameProcessorCfg.json",
    "bvc/bvc_wb_inbound_7M_cmpr_2.ort",
];

/// Energy-transfer window weights, oldest -> newest (look-back 10, look-ahead 7).
const ENERGY_WEIGHTS: [f32; 18] = [
    2.1917e-31, 2.4035e-28, 2.6358e-25, 2.8905e-22, 3.1698e-19, 3.4761e-16, 3.812e-13, 4.1803e-10, 4.5843e-07, 0.00050273,
    0.55131, 0.24772, 0.11131, 0.050014, 0.022473, 0.010098, 0.0045371, 0.0020387,
];

/// Embedder-input rounding to int16 steps: truncate x * 2^15, wrap to int16, divide by 2^15.
fn quantize_int16(x: &[f32]) -> Vec<f32> {
    x.iter().map(|&v| ((v * 32768.0) as i32 as i16) as f32 / 32768.0).collect()
}

fn mean_square_f32(x: &[f32]) -> f64 {
    (x.iter().map(|&v| (v as f64) * (v as f64)).sum::<f64>() / x.len() as f64) as f32 as f64
}

/// Low-energy freeze gate: after `frames_to_freeze` quiet hops the models are skipped and silence is output.
struct FreezeGate {
    enabled: bool,
    freeze: f64,
    wakeup: f64,
    frames_to_freeze: u32,
    use_clean: bool,
    low_count: u32,
    is_low: bool,
    onset: bool,
}

impl FreezeGate {
    fn new(p: Option<&Value>) -> Self {
        let get = |k: &str, d: f64| p.and_then(|p| p.get(k)).and_then(Value::as_f64).unwrap_or(d);
        let flag = |k: &str, d: bool| p.and_then(|p| p.get(k)).and_then(Value::as_bool).unwrap_or(d);
        let scale = |v: f64| ((v as f32) * (2.0f32).powi(-30)) as f64;
        Self {
            enabled: flag("isEnabled", true),
            freeze: scale(get("freezeEnergyInt16Scale", 700.0)),
            wakeup: scale(get("wakeupEnergyInt16Scale", 710.0)),
            frames_to_freeze: get("lowEnergyFrameCountToFreeze", 15.0) as u32,
            use_clean: flag("freezeOnCleanEnergy", true),
            low_count: 0,
            is_low: false,
            onset: false,
        }
    }

    fn reset(&mut self) {
        self.low_count = 0;
        self.is_low = false;
        self.onset = false;
    }

    /// True when the hop is frozen (inference skipped, silence emitted).
    fn update(&mut self, raw: &[f32], clean: &[f32]) -> bool {
        if !self.enabled {
            return false;
        }
        let e = mean_square_f32(if self.use_clean { clean } else { raw });
        if e < self.freeze || (self.is_low && e < self.wakeup) {
            self.low_count += 1;
            self.is_low = true;
            return self.low_count >= self.frames_to_freeze;
        }
        if self.low_count >= self.frames_to_freeze {
            self.onset = true;
        }
        self.low_count = 0;
        self.is_low = false;
        false
    }
}

/// Matches the generated hop's loudness to the clean input over a look-back / look-ahead window (a slow AGC).
struct EnergyTransfer {
    scale_coeff: f32,
    window: usize,
    output_alpha: f32,
    moving_alpha: f32,
    increasing_alpha: f32,
    limit_scale: bool,
    scale_max: f32,
    divider: f32,
    history: VecDeque<f32>,
    gain: f32,
    generated_energy: f32,
    peak: f32,
}

impl EnergyTransfer {
    fn new(c: &Value) -> Result<Self, String> {
        let num = |k: &str| c.get(k).and_then(Value::as_f64).ok_or_else(|| format!("energyPostprocParams: '{k}' missing"));
        let window = num("lookHeadFrameCount")? as usize + num("lookBackFrameCount")? as usize + 1;
        if window != ENERGY_WEIGHTS.len() {
            return Err("energy window is fixed at 18 weights".into());
        }
        let divider = num("dividerCoeff")? as f32;
        if divider == 0.0 {
            return Err("dividerCoeff must be nonzero".into());
        }
        Ok(Self {
            scale_coeff: num("scaleCoeff")? as f32,
            window,
            output_alpha: num("outputAlpha")? as f32,
            moving_alpha: num("movingAlpha")? as f32,
            increasing_alpha: num("increasingMovingAlpha")? as f32,
            limit_scale: c.get("limitScale").and_then(Value::as_bool).unwrap_or(false),
            scale_max: num("scaleMaxValue")? as f32,
            divider,
            history: VecDeque::with_capacity(window + 1),
            gain: 1.0,
            generated_energy: 0.0,
            peak: 0.0,
        })
    }

    fn reset(&mut self) {
        self.history.clear();
        self.gain = 1.0;
        self.generated_energy = 0.0;
        self.peak = 0.0;
    }

    /// Population variance, accumulated in f64.
    fn energy(x: &[f32]) -> f32 {
        let n = x.len() as f64;
        let mean = x.iter().map(|&v| v as f64).sum::<f64>() / n;
        let sq = x.iter().map(|&v| (v * v) as f64).sum::<f64>() / n;
        (sq - mean * mean).max(0.0) as f32
    }

    fn process(&mut self, reference: &[f32], generated: &[f32]) -> Vec<f32> {
        let mut out: Vec<f32> = generated.iter().map(|v| v * self.scale_coeff).collect();
        let peak = out.iter().fold(0f32, |m, v| m.max(v.abs()));
        let (re, ge) = (Self::energy(reference), Self::energy(&out));
        if self.history.is_empty() {
            self.history.push_back(re);
            self.generated_energy = ge;
            self.peak = peak;
        } else {
            self.peak = self.peak.max(peak);
            let a = self.output_alpha as f64;
            self.generated_energy = ((1.0 - a) * self.generated_energy as f64 + (self.output_alpha * ge) as f64) as f32;
            if self.window - 1 <= self.history.len() {
                self.history.push_back(re);
                let mut weighted = 0f32;
                for (w, v) in ENERGY_WEIGHTS.iter().zip(&self.history) {
                    weighted += w * v;
                }
                let target = (weighted / (self.generated_energy + 1.0e-5)).sqrt();
                let alpha = if target <= self.gain { self.moving_alpha } else { self.increasing_alpha };
                let mut gain = ((1.0 - alpha as f64) * self.gain as f64 + (alpha * target) as f64) as f32;
                if self.limit_scale {
                    let cap = if self.scale_max >= 0.0 {
                        self.scale_max
                    } else if self.peak > 0.0 {
                        (1.0 / self.peak as f64) as f32
                    } else {
                        f32::INFINITY
                    };
                    gain = gain.min(cap);
                }
                self.gain = gain;
                self.history.pop_front();
                let g = self.gain / self.divider;
                out.iter_mut().for_each(|v| *v *= g);
                return out;
            }
            self.history.push_back(re);
        }
        self.gain = 1.0;
        out
    }
}

/// Content encoder: `mel2ppg_first.ort` fills each Conformer cache from the first frame, then `mel2ppg.ort` runs.
struct Mel2Ppg {
    steady: StatefulModel,
    first: Session,
    fresh: bool,
}

impl Mel2Ppg {
    fn load(dir: &Path, threads: usize) -> Result<Self, String> {
        let steady = StatefulModel::load(&dir.join("mel2ppg.ort"), threads, None)?;
        let first = make_session(&dir.join("mel2ppg_first.ort"), threads)?;
        let names: Vec<String> = first.outputs().iter().skip(1).map(|o| o.name().to_string()).collect();
        let want: Vec<String> = steady.pairs.iter().map(|(_, o)| o.clone()).collect();
        if names != want {
            return Err("mel2ppg_first.ort: its states do not match mel2ppg.ort's".into());
        }
        Ok(Self { steady, first, fresh: true })
    }

    fn reset(&mut self) {
        self.steady.reset();
        self.fresh = true;
    }

    fn process(&mut self, mel: &[f32]) -> Result<Vec<f32>, String> {
        let y = if self.fresh {
            let feed: Feed = vec![(Cow::Borrowed("mel"), view(&[1, 1, 2, 80], mel)?)];
            let mut out = run(&mut self.first, feed)?;
            let states = out.split_off(1);
            self.steady.set_states(states)?;
            self.fresh = false;
            out.pop().unwrap().data
        } else {
            self.steady.process(mel)?
        };
        if y.len() != PPG_DIM || !y.iter().all(|v| v.is_finite()) {
            return Err("invalid mel2ppg output".into());
        }
        Ok(y)
    }
}

/// Stage outputs of one hop (golden tests and diagnostics). `None` when the freeze gate held the hop.
pub struct HopTrace {
    pub reference: Vec<f32>,
    pub mel80: Vec<f32>,
    pub ppg: Vec<f32>,
    pub emb: Vec<f32>,
    pub generated: Vec<f32>,
}

pub struct AccConv {
    mel: StreamingMel,
    emb_mel: StreamingMel,
    emb_exp: f32,
    emb_dim: usize,
    skip_frames: bool,
    round_emb: bool,
    gate: FreezeGate,
    mel2ppg: Mel2Ppg,
    wav2emb: StatefulModel,
    ppg2wav: StatefulModel,
    energy: Option<EnergyTransfer>,
    bvc: Option<bvc::OutboundBvc>,
    emb: Vec<f32>,
    hop_index: u64,
    bvc_busy: Duration,
    dsp_busy: Duration,
}

impl AccConv {
    /// `dir`: an acc_conv `outbound` folder (see [`MODEL_FILES`]). `threads`: ONNX Runtime intra-op threads.
    pub fn load(dir: &Path, threads: usize) -> Result<Self, String> {
        let missing: Vec<&str> = MODEL_FILES.iter().copied().filter(|f| !dir.join(f).is_file()).collect();
        if !missing.is_empty() {
            return Err(format!("{} is missing {}", dir.display(), missing.join(", ")));
        }
        let cfg: Value = serde_json::from_slice(&std::fs::read(dir.join("FrameProcessorCfg.json")).map_err(|e| format!("FrameProcessorCfg.json: {e}"))?)
            .map_err(|e| format!("FrameProcessorCfg.json: {e}"))?;
        let get = |v: &Value, k: &str| v.get(k).cloned().ok_or_else(|| format!("FrameProcessorCfg.json: '{k}' missing"));
        if get(&cfg, "hopLength")?.as_u64() != Some(HOP as u64) {
            return Err("FrameProcessorCfg.json: unsupported hopLength".into());
        }
        let pre = get(&cfg, "preprocParams")?;
        let emb = get(&cfg, "wavToEmbPreprocessingParams")?;
        let flag = |v: &Value, k: &str| v.get(k).and_then(Value::as_bool).ok_or_else(|| format!("FrameProcessorCfg.json: '{k}' missing"));
        let net = get(&cfg, "networkParams")?;
        let ar_type = cfg.get("arType").and_then(Value::as_str).unwrap_or("StreamVC");
        let mut s = Self {
            mel: StreamingMel::new(MelConfig::from_json(&pre)?, true),
            emb_mel: StreamingMel::new(MelConfig::from_json(&get(&emb, "preprocParams")?)?, flag(&emb, "isNormEmbedderInput")?),
            emb_exp: get(&emb, "embMelExp")?.as_f64().ok_or("embMelExp")? as f32,
            emb_dim: get(&emb, "embInputDim")?.as_u64().ok_or("embInputDim")? as usize,
            skip_frames: flag(&emb, "isSkipFrame")?,
            round_emb: ar_type == "StreamVC" && flag(&emb, "isRoundEmbedderInput")?,
            gate: FreezeGate::new(cfg.get("freezeParams")),
            mel2ppg: Mel2Ppg::load(dir, threads)?,
            wav2emb: StatefulModel::load(&dir.join("wav2emb.ort"), threads, Some((&get(&net, "pitchInOutStateMapping")?, &get(&net, "pitchInputStates")?)))?,
            ppg2wav: StatefulModel::load(&dir.join("ppg2wav.ort"), threads, Some((&get(&net, "vocoderInOutStateMapping")?, &get(&net, "vocoderInputStates")?)))?,
            energy: Some(EnergyTransfer::new(&get(&cfg, "energyPostprocParams")?)?),
            bvc: Some(bvc::OutboundBvc::load(&dir.join("bvc"), threads, 100.0)?),
            emb: vec![0.0; EMB_DIM],
            hop_index: 0,
            bvc_busy: Duration::ZERO,
            dsp_busy: Duration::ZERO,
        };
        s.reset()?;
        Ok(s)
    }

    /// Back to the start state, then one zero hop through every network (its output dropped): the first real hop
    /// continues from the states that warm-up leaves, exactly like the reference.
    pub fn reset(&mut self) -> Result<(), String> {
        self.mel.reset();
        self.emb_mel.reset();
        self.mel2ppg.reset();
        self.wav2emb.reset();
        self.ppg2wav.reset();
        self.gate.reset();
        if let Some(e) = self.energy.as_mut() {
            e.reset();
        }
        if let Some(b) = self.bvc.as_mut() {
            b.reset();
        }
        self.hop_index = 0;
        let zeros = vec![0f32; HOP];
        let ei = self.embedding_input(&zeros);
        self.emb = self.wav2emb.process(&ei)?;
        let ppg = self.mel2ppg.process(&self.mel.process(&zeros))?;
        let mut g = ppg;
        g.extend_from_slice(&self.emb);
        self.ppg2wav.process(&g)?;
        Ok(())
    }

    fn embedding_input(&mut self, x: &[f32]) -> Vec<f32> {
        let mel = self.emb_mel.process(x);
        mel.iter().take(self.emb_dim).map(|v| v.max(0.0).powf(self.emb_exp)).collect()
    }

    /// One live 320-sample hop in, one out (the noise reference cleans each hop as it arrives).
    pub fn stream_hop(&mut self, hop: &[f32]) -> Result<Vec<f32>, String> {
        Ok(self.stream_hop_traced(hop)?.0)
    }

    pub fn stream_hop_traced(&mut self, hop: &[f32]) -> Result<(Vec<f32>, Option<HopTrace>), String> {
        if hop.len() != HOP {
            return Err(format!("expected {HOP} samples, got {}", hop.len()));
        }
        let t0 = Instant::now();
        let samples: Vec<f32> = hop.iter().map(|v| v.clamp(-1.0, 1.0)).collect();
        let reference: Vec<f32> = match self.bvc.as_mut() {
            Some(b) => b.stream(&samples)?.into_iter().map(|v| v.clamp(-1.0, 1.0)).collect(),
            None => samples.clone(),
        };
        let t1 = Instant::now();
        self.bvc_busy += t1 - t0;
        if self.gate.update(&samples, &reference) {
            self.hop_index += 1;
            return Ok((vec![0.0; HOP], None));
        }
        let src = if self.round_emb { quantize_int16(&reference) } else { reference.clone() };
        let ei = self.embedding_input(&src);
        if !self.skip_frames || (self.hop_index & 1) == 0 || self.gate.onset {
            self.emb = self.wav2emb.process(&ei)?;
            self.gate.onset = false;
        }
        let mel80 = self.mel.process(&samples);
        let ppg = self.mel2ppg.process(&mel80)?;
        let mut g = ppg.clone();
        g.extend_from_slice(&self.emb);
        let generated = self.ppg2wav.process(&g)?;
        if generated.len() != HOP {
            return Err(format!("ppg2wav returned {} samples", generated.len()));
        }
        let mut out = match self.energy.as_mut() {
            Some(e) => e.process(&reference, &generated),
            None => generated.clone(),
        };
        out.iter_mut().for_each(|v| *v = v.clamp(-1.0, 1.0));
        self.hop_index += 1;
        self.dsp_busy += t1.elapsed();
        Ok((out, Some(HopTrace { reference, mel80, ppg, emb: self.emb.clone(), generated })))
    }

    /// (content + voice networks and the DSP around them, generator) since the last call.
    pub fn take_busy(&mut self) -> (Duration, Duration) {
        let gen = self.ppg2wav.take_busy();
        let bvc = std::mem::take(&mut self.bvc_busy);
        let total = std::mem::take(&mut self.dsp_busy);
        let _ = (self.mel2ppg.steady.take_busy(), self.wav2emb.take_busy());
        if let Some(b) = self.bvc.as_mut() {
            let _ = b.take_busy();
        }
        (bvc + total.saturating_sub(gen), gen)
    }
}
