//! Streaming spectral frontends (80-mel content path, 160-mel voice path): a port of acc_conv `frontend.py`.
//! Causal, left-padded: each `hop_length` samples give one frame over the last `win_length` samples. Symmetric
//! Hann window, Slaney mel filters (area-normalised), magnitude `sqrt(re^2 + im^2 + 1e-10)` in f64, optional
//! per-frame level normalisation against a running mean of speech-frame energies, optional natural log.

use realfft::{RealFftPlanner, RealToComplex};
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::Arc;

const MAGNITUDE_FLOOR: f64 = 1.0e-10;
const LOG_FLOOR: f32 = 1.0e-10;

fn hz_to_mel(f: f64, htk: bool) -> f64 {
    if htk {
        return 2595.0 * (1.0 + f / 700.0).log10();
    }
    let f_sp = 200.0 / 3.0;
    let (min_log_hz, logstep) = (1000.0, (6.4f64).ln() / 27.0);
    if f >= min_log_hz { min_log_hz / f_sp + (f / min_log_hz).ln() / logstep } else { f / f_sp }
}

fn mel_to_hz(m: f64, htk: bool) -> f64 {
    if htk {
        return 700.0 * (10f64.powf(m / 2595.0) - 1.0);
    }
    let f_sp = 200.0 / 3.0;
    let (min_log_hz, logstep) = (1000.0, (6.4f64).ln() / 27.0);
    let min_log_mel = min_log_hz / f_sp;
    if m >= min_log_mel { min_log_hz * (logstep * (m - min_log_mel)).exp() } else { m * f_sp }
}

/// Triangular mel filters `[n_mels][n_fft/2 + 1]` (row-major), computed in f64 like librosa, stored as f32.
pub fn mel_filter_bank(sr: f64, n_fft: usize, n_mels: usize, fmin: f64, fmax: f64, htk: bool, normalize: bool) -> Vec<f32> {
    let fmax = if fmax <= 0.0 { sr / 2.0 } else { fmax };
    let bins = n_fft / 2 + 1;
    let fft_freq: Vec<f64> = (0..bins).map(|i| sr / 2.0 * i as f64 / (bins - 1) as f64).collect();
    let (lo, hi) = (hz_to_mel(fmin, htk), hz_to_mel(fmax, htk));
    let hz: Vec<f64> = (0..n_mels + 2).map(|i| mel_to_hz(lo + (hi - lo) * i as f64 / (n_mels + 1) as f64, htk)).collect();
    let mut w = vec![0f32; n_mels * bins];
    for m in 0..n_mels {
        let (w_lo, w_hi) = (hz[m + 1] - hz[m], hz[m + 2] - hz[m + 1]);
        let enorm = if normalize { 2.0 / (hz[m + 2] - hz[m]) } else { 1.0 };
        for (k, &f) in fft_freq.iter().enumerate() {
            let lower = -(hz[m] - f) / w_lo;
            let upper = (hz[m + 2] - f) / w_hi;
            w[m * bins + k] = (0f64.max(lower.min(upper)) * enorm) as f32;
        }
    }
    w
}

#[derive(Clone, Debug)]
pub struct MelConfig {
    pub sample_rate: usize,
    pub hop_length: usize,
    pub win_length: usize,
    pub n_mels: usize,
    pub fmin: f64,
    pub fmax: f64,
    pub htk: bool,
    pub normalize: bool,
    pub log_output: bool,
    pub ref_amplitude: f64,
    pub ref_energy: f64,
    pub ref_frame_count: usize,
}

impl MelConfig {
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let num = |k: &str| v.get(k).and_then(Value::as_f64).ok_or_else(|| format!("FrameProcessorCfg: '{k}' missing"));
        let flag = |k: &str| v.get(k).and_then(Value::as_bool).ok_or_else(|| format!("FrameProcessorCfg: '{k}' missing"));
        Ok(Self {
            sample_rate: num("mel2ppgWorkingSamplingRate")? as usize,
            hop_length: num("fftHopLength")? as usize,
            win_length: num("fftWinLength")? as usize,
            n_mels: num("nMelChannels")? as usize,
            fmin: num("melFmin")?,
            fmax: num("melFmax")?,
            htk: flag("isHtk")?,
            normalize: flag("isNormalization")?,
            log_output: flag("isLogOut")?,
            ref_amplitude: num("refAmplitude")?,
            ref_energy: num("refEn")?,
            ref_frame_count: num("refEnFrCount")? as usize,
        })
    }
}

pub struct StreamingMel {
    pub cfg: MelConfig,
    pub normalize_input: bool,
    window: Vec<f32>,
    filters: Vec<f32>,
    bins: usize,
    tail: Vec<f32>,
    energies: VecDeque<f64>,
    fft: Arc<dyn RealToComplex<f32>>,
    frame: Vec<f32>,
    spec: Vec<realfft::num_complex::Complex<f32>>,
    scratch: Vec<realfft::num_complex::Complex<f32>>,
    magnitude: Vec<f32>,
}

impl StreamingMel {
    pub fn new(cfg: MelConfig, normalize_input: bool) -> Self {
        let n = cfg.win_length;
        // numpy.hanning: symmetric, 0.5 - 0.5 cos(2 pi i / (N - 1)), in f64.
        let window = (0..n).map(|i| (0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / (n - 1) as f64).cos()) as f32).collect();
        let filters = mel_filter_bank(cfg.sample_rate as f64, n, cfg.n_mels, cfg.fmin, cfg.fmax, cfg.htk, cfg.normalize);
        let fft = RealFftPlanner::<f32>::new().plan_fft_forward(n);
        let spec = fft.make_output_vec();
        let scratch = fft.make_scratch_vec();
        let mut s = Self {
            bins: n / 2 + 1,
            tail: vec![0.0; n - cfg.hop_length],
            energies: VecDeque::with_capacity(cfg.ref_frame_count + 1),
            frame: vec![0.0; n],
            magnitude: vec![0.0; n / 2 + 1],
            cfg,
            normalize_input,
            window,
            filters,
            fft,
            spec,
            scratch,
        };
        s.reset();
        s
    }

    pub fn reset(&mut self) {
        self.tail.fill(0.0);
        self.energies.clear();
        // The energy history starts with one value: refAmplitude squared in f32.
        self.energies.push_back((self.cfg.ref_amplitude as f32 * self.cfg.ref_amplitude as f32) as f64);
    }

    /// `samples.len()` must be a positive multiple of `hop_length`. Returns `frames * n_mels` values, frame-major.
    pub fn process(&mut self, samples: &[f32]) -> Vec<f32> {
        let hop = self.cfg.hop_length;
        assert!(!samples.is_empty() && samples.len() % hop == 0, "expected a multiple of {hop} samples");
        let mut out = Vec::with_capacity(samples.len() / hop * self.cfg.n_mels);
        for chunk in samples.chunks(hop) {
            let keep = self.tail.len();
            self.frame[..keep].copy_from_slice(&self.tail);
            self.frame[keep..].copy_from_slice(chunk);
            self.tail.copy_from_slice(&self.frame[hop..]);
            let gain = self.frame_gain();
            let mut buf: Vec<f32> = self.frame.iter().zip(&self.window).map(|(x, w)| (x * gain) * w).collect();
            self.fft.process_with_scratch(&mut buf, &mut self.spec, &mut self.scratch).expect("fft size");
            for (m, c) in self.magnitude.iter_mut().zip(&self.spec) {
                let (re, im) = (c.re as f64, c.im as f64);
                *m = (re * re + im * im + MAGNITUDE_FLOOR).sqrt() as f32;
            }
            for row in self.filters.chunks(self.bins) {
                let v: f32 = row.iter().zip(&self.magnitude).map(|(a, b)| a * b).sum();
                out.push(if self.cfg.log_output { v.max(LOG_FLOOR).ln() } else { v });
            }
        }
        out
    }

    /// Per-frame level normalisation: scale so the running mean speech-frame energy maps to `refAmplitude`.
    fn frame_gain(&mut self) -> f32 {
        if !self.normalize_input {
            return 1.0;
        }
        let energy = (self.frame.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>() / self.frame.len() as f64) as f32 as f64;
        if energy >= self.cfg.ref_energy {
            if self.energies.len() == self.cfg.ref_frame_count {
                self.energies.pop_front();
            }
            self.energies.push_back(energy);
        }
        let mean = (self.energies.iter().sum::<f64>() / self.energies.len() as f64) as f32;
        let reference = (mean as f64).sqrt();
        if reference <= 0.0 { 1.0 } else { (self.cfg.ref_amplitude / reference) as f32 }
    }
}
