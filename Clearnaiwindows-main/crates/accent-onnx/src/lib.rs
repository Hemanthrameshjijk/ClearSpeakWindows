//! Real-time accent conversion (Indian -> American English) with ONNX Runtime, using the acc_conv engine
//! ([`accconv`], a Rust port of the reference `standalone_ac` Python package, checked against its fixtures in
//! `tests/golden_accconv.rs`).
//!
//! Signal path of [`AccentStream`]: 16 kHz mono -> [`accconv::AccConv`] (20 ms hops: content encoder + live voice
//! code -> generator) -> 16 kHz mono. The output keeps the speaker's OWN voice; only the pronunciation changes, so
//! there is no voice to choose. The voice constants below stay only so saved settings and older screens still parse.

pub mod accconv;
pub mod causal_resampler;
pub mod npz;
pub mod ort_util;
pub mod pipeline;
pub mod resample;

use npz::Npz;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Voice index `i + 1` is `VOICE_NAMES[i]` (the key in `american_voices.npz`). Saved settings store the index, so
/// new voices are only ever added at the end: 1-3 male 1-3, 4-6 female 1-3, 7-8 male 4-5, 9-10 female 4-5.
pub const VOICE_NAMES: [&str; 10] = [
    "american_male_1",
    "american_male_2",
    "american_male_3",
    "american_female_1",
    "american_female_2",
    "american_female_3",
    "american_male_4",
    "american_male_5",
    "american_female_4",
    "american_female_5",
];

/// Voice picker labels (without "Off"): choice `i` is voice index `i + 1`.
pub const VOICE_CHOICES: [&str; 10] = [
    "American male 1",
    "American male 2",
    "American male 3",
    "American female 1",
    "American female 2",
    "American female 3",
    "American male 4",
    "American male 5",
    "American female 4",
    "American female 5",
];

/// Voice indexes by gender, in picker order; position `p` in one list pairs with position `p` in the other.
pub const MALE_VOICES: [u8; 5] = [1, 2, 3, 7, 8];
pub const FEMALE_VOICES: [u8; 5] = [4, 5, 6, 9, 10];

/// Files that make up the model bundle, relative to `app_models` (what `setup.rs` ships / compares): the acc_conv
/// `outbound` model folder, `bvc/` included.
pub const BUNDLE_FILES: [&str; 7] = accconv::MODEL_FILES;

/// "My voice": how much of the agent's own fingerprint goes into the speaker vector; the rest is the nearest of the
/// trained American voices. Own-voice test (24 Nov, 3 speakers, ECAPA similarity of the output to the speaker): for
/// a speaker far from every trained voice, nearest voice +0.27, 70% own +0.40, 100% own +0.54; speakers close to a
/// trained voice scored ~+0.9 either way. 70% keeps more of the person while staying near voices the model knows.
pub const OWN_VOICE_SHARE: f32 = 0.7;
/// Length of a voice fingerprint (ECAPA).
pub const FINGERPRINT_LEN: usize = 192;

/// `share` of the unit-length `own` fingerprint plus the rest of the most similar trained voice, made unit-length
/// again (the trained voices are unit-length too). Same recipe as the own-voice test.
pub fn own_speaker(own: &[f32], voices: &BTreeMap<String, Vec<f32>>, share: f32) -> Result<Vec<f32>, String> {
    if own.len() != FINGERPRINT_LEN || !own.iter().all(|v| v.is_finite()) {
        return Err(format!("voice fingerprint must be {FINGERPRINT_LEN} numbers"));
    }
    let unit = |v: &[f32]| -> Vec<f32> {
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-12);
        v.iter().map(|x| x / n).collect()
    };
    let own = unit(own);
    let dot = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>();
    let nearest = voices
        .values()
        .filter(|v| v.len() == FINGERPRINT_LEN)
        .max_by(|a, b| dot(a, &own).total_cmp(&dot(b, &own)))
        .ok_or("no trained voices")?;
    let near = unit(nearest);
    Ok(unit(&own.iter().zip(&near).map(|(o, n)| share * o + (1.0 - share) * n).collect::<Vec<_>>()))
}

/// The trained voice (index, 1-based as in [`VOICE_NAMES`]) most like the `own` fingerprint: the one My voice is
/// blended with, and the comparison voice in the My voice preview.
pub fn nearest_voice(models: &Path, own: &[f32]) -> Result<u8, String> {
    let vz = Npz::open(&models.join("american_voices.npz"))?;
    let dot = |a: &[f32]| a.iter().zip(own).map(|(x, y)| x * y).sum::<f32>();
    let mut best = (0u8, f32::NEG_INFINITY);
    for (i, name) in VOICE_NAMES.iter().enumerate() {
        let d = dot(&vz.f32s(name)?);
        if d > best.1 {
            best = (i as u8 + 1, d);
        }
    }
    Ok(best.0)
}

/// Load `onnxruntime.dll` once for the process.
pub fn init_runtime(dll: &Path) -> Result<(), String> {
    ort_util::init_ort(dll)
}

/// The accent engine as the app drives it: any number of 16 kHz samples in, the same number out once a full 20 ms
/// hop is available (the rest waits for the next push).
pub struct AccentStream {
    engine: accconv::AccConv,
    pending: Vec<f32>,
}

impl AccentStream {
    /// `voice` is ignored: the engine always speaks with the speaker's own voice.
    pub fn load(models: &Path, threads: usize, _voice: &str) -> Result<Self, String> {
        Ok(Self { engine: accconv::AccConv::load(models, threads)?, pending: Vec::with_capacity(4 * accconv::HOP) })
    }

    /// Kept for the app's voice plumbing; there is no voice to set.
    pub fn set_voice(&mut self, _voice: &str) -> Result<(), String> {
        Ok(())
    }

    /// Kept for the app's "My voice" plumbing; the engine already keeps the speaker's own voice.
    pub fn set_own_voice(&mut self, _own: &[f32]) -> Result<(), String> {
        Ok(())
    }

    pub fn reset(&mut self) {
        self.pending.clear();
        if let Err(e) = self.engine.reset() {
            eprintln!("accent reset failed: {e}");
        }
    }

    /// Delay of the model chain in ms (the converter's own ~200 ms), excluding pushes, resamplers and buffers.
    pub fn algorithmic_latency_ms(&self) -> f32 {
        accconv::MODEL_DELAY_MS
    }

    /// 16 kHz in -> 16 kHz out, whole hops only (a partial hop waits for the next push).
    pub fn push(&mut self, x16: &[f32]) -> Result<Vec<f32>, String> {
        self.pending.extend_from_slice(x16);
        let hops = self.pending.len() / accconv::HOP;
        let mut out = Vec::with_capacity(hops * accconv::HOP);
        for i in 0..hops {
            out.extend(self.engine.stream_hop(&self.pending[i * accconv::HOP..(i + 1) * accconv::HOP])?);
        }
        self.pending.drain(..hops * accconv::HOP);
        Ok(out)
    }

    /// Pads the last partial hop with silence and converts it.
    pub fn flush(&mut self) -> Result<Vec<f32>, String> {
        if self.pending.is_empty() {
            return Ok(Vec::new());
        }
        let n = self.pending.len();
        self.pending.resize(accconv::HOP, 0.0);
        let mut out = self.push(&[])?;
        out.truncate(n);
        Ok(out)
    }

    /// Time spent (noise reference + content + voice + DSP, generator) since the last call.
    pub fn take_busy(&mut self) -> (Duration, Duration) {
        self.engine.take_busy()
    }
}

/// Where the model bundle lives: `ACCENT_MODELS_DIR`, else `app_models` next to the exe, else
/// `%LOCALAPPDATA%\ClearSpeak\app_models`.
pub fn find_models_dir() -> Option<PathBuf> {
    let ok = |p: &PathBuf| BUNDLE_FILES.iter().all(|f| p.join(f).exists());
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("ACCENT_MODELS_DIR") {
        cands.push(p.into());
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            cands.push(d.join("app_models"));
        }
    }
    if let Ok(l) = std::env::var("LOCALAPPDATA") {
        cands.push(PathBuf::from(l).join("ClearSpeak").join("app_models"));
    }
    cands.into_iter().find(ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn axis(i: usize) -> Vec<f32> {
        let mut v = vec![0.0; FINGERPRINT_LEN];
        v[i] = 1.0;
        v
    }

    fn voices() -> BTreeMap<String, Vec<f32>> {
        [("a", axis(0)), ("b", axis(1))].into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    }

    #[test]
    fn my_voice_is_70_percent_own_plus_the_nearest_trained_voice() {
        // Own voice mostly like "b", partly something no trained voice has.
        let mut own = vec![0.0; FINGERPRINT_LEN];
        own[1] = 0.6;
        own[2] = 0.8;
        let s = own_speaker(&own, &voices(), 0.7).unwrap();
        let norm = s.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-5, "unit length like the trained voices");
        assert_eq!(s[0], 0.0, "the far voice 'a' is not used");
        // before re-normalising: b = 0.7*0.6 + 0.3 = 0.72, own part = 0.7*0.8 = 0.56
        assert!((s[1] / s[2] - 0.72 / 0.56).abs() < 1e-4, "{} {}", s[1], s[2]);
    }

    #[test]
    fn a_voice_equal_to_a_trained_one_stays_that_voice() {
        let s = own_speaker(&axis(0), &voices(), 0.7).unwrap();
        assert!((s[0] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn a_broken_fingerprint_is_refused() {
        assert!(own_speaker(&[1.0; 10], &voices(), 0.7).is_err());
        let mut nan = axis(0);
        nan[3] = f32::NAN;
        assert!(own_speaker(&nan, &voices(), 0.7).is_err());
    }
}
