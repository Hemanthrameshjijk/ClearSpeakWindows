//! Speaker side (what the agent hears), every combination: runs the real caller-side stages - RNNoise, background
//! voice removal (Hush or DeepFilterNet), Studio voice (each preset), loud-sound protection + ceiling, and the
//! exposure meter - over a test call (clean speech + noise + a second voice + sudden loud sounds), in the order of
//! `engine::spawn_speaker_pipeline`, and measures each combination. Also switches every feature on and off while the
//! call plays, as an agent or the Admin Server's rules do.
//!
//! Not run with the normal tests (it loads the models and takes a while). Run it with:
//!   set CS_SPEECH_DIR=<folder with 48 kHz mono 16-bit speech WAVs>
//!   set CS_SPEAKER_OUT=<folder for the processed WAVs (optional)>
//!   cargo test --release -p clearspeak-app --lib speaker_check -- --ignored --nocapture

use std::path::{Path, PathBuf};
use std::time::Instant;

use dsp_core::{Stage, FRAME_SAMPLES};

const RATE: usize = 48_000;

fn read_wav_mono(path: &Path) -> Option<Vec<f32>> {
    let b = std::fs::read(path).ok()?;
    if b.len() < 44 || &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return None;
    }
    let (mut i, mut rate, mut ch, mut bits) = (12usize, 0u32, 0u16, 0u16);
    while i + 8 <= b.len() {
        let id = &b[i..i + 4];
        let len = u32::from_le_bytes(b[i + 4..i + 8].try_into().ok()?) as usize;
        let body = &b[i + 8..(i + 8 + len).min(b.len())];
        if id == b"fmt " && body.len() >= 16 {
            ch = u16::from_le_bytes([body[2], body[3]]);
            rate = u32::from_le_bytes(body[4..8].try_into().ok()?);
            bits = u16::from_le_bytes([body[14], body[15]]);
        } else if id == b"data" {
            if rate as usize != RATE || ch != 1 || bits != 16 {
                return None;
            }
            return Some(body.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0).collect());
        }
        i += 8 + len + (len & 1);
    }
    None
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
}

fn db(v: f32) -> f32 {
    20.0 * v.max(1e-9).log10()
}

fn scale_to(x: &mut [f32], target_db: f32) {
    let g = 10f32.powf((target_db - db(rms(x))) / 20.0);
    x.iter_mut().for_each(|v| *v *= g);
}

/// The test call: `clean` (the caller), `noisy` (what reaches the PC), and per frame whether the caller speaks and
/// whether a loud sound is on.
struct TestCall {
    clean: Vec<f32>,
    noisy: Vec<f32>,
    speech: Vec<bool>,
    shock: Vec<bool>,
}

fn test_call(dir: &Path, secs: usize) -> TestCall {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir).expect("CS_SPEECH_DIR").flatten().map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("wav"))).collect();
    files.sort();
    let want = secs * RATE;
    let (mut caller, mut other) = (Vec::new(), Vec::new());
    for f in &files {
        let Some(x) = read_wav_mono(f) else { continue };
        if caller.len() < want {
            caller.extend_from_slice(&x);
            caller.extend(std::iter::repeat_n(0.0, RATE / 2)); // pauses between sentences: noise-only frames
        } else if other.len() < want {
            other.extend_from_slice(&x);
        } else {
            break;
        }
    }
    assert!(caller.len() >= want && other.len() >= want, "need about {} s of speech in CS_SPEECH_DIR", 2 * secs);
    caller.truncate(want);
    other.truncate(want);
    scale_to(&mut caller, -26.0);
    scale_to(&mut other, -38.0); // a voice in the caller's room, 12 dB below the caller
    // Steady noise (a fan / street), about 15 dB below the caller.
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut noise: Vec<f32> = (0..want)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed as f32 / u64::MAX as f32) * 2.0 - 1.0
        })
        .collect();
    let mut lp = 0.0f32;
    for v in noise.iter_mut() {
        lp = 0.9 * lp + 0.1 * *v; // darker than white, like real background noise
        *v = lp;
    }
    scale_to(&mut noise, -41.0);
    let mut noisy: Vec<f32> = (0..want).map(|i| caller[i] + other[i] + noise[i]).collect();
    // Five sudden loud sounds (a feedback squeal / dropped handset): 200 ms of a near full-scale 2 kHz tone.
    let frames = want / FRAME_SAMPLES;
    let mut shock = vec![false; frames];
    for k in 1..=5 {
        let start = k * want / 6;
        for (j, v) in noisy[start..start + RATE / 5].iter_mut().enumerate() {
            *v += 0.95 * (2.0 * std::f32::consts::PI * 2000.0 * j as f32 / RATE as f32).sin();
        }
        for f in shock.iter_mut().take((start + RATE / 5) / FRAME_SAMPLES + 1).skip(start / FRAME_SAMPLES) {
            *f = true;
        }
    }
    let speech = (0..frames).map(|f| rms(&caller[f * FRAME_SAMPLES..(f + 1) * FRAME_SAMPLES]) > 10f32.powf(-40.0 / 20.0)).collect();
    TestCall { clean: caller, noisy, speech, shock }
}

/// The caller-side stages, built as `engine::build_engine` builds them.
struct Chain {
    noise: Box<dyn Stage>,
    bvc: Box<dyn Stage>,
    studio: Box<dyn Stage>,
    shock: dsp_core::ShockGuard,
    ceiling: dsp_core::OutputLimiter,
    backend: dsp_core::SharedPreset,
    strength: dsp_core::SharedPreset,
    switches: [dsp_core::SmoothSwitch; 4],
}

fn chain(assets: &Path, studio_preset: u8) -> Chain {
    let strength = dsp_core::SharedPreset::new(2); // the caller side's default (Gentle)
    let hush: Box<dyn Stage> = match bvc_hush::HushBvcStage::try_load_named(assets, bvc_hush::SPEAKER_DLL_FILE_NAME) {
        Ok(mut s) => {
            s.set_strength_source(strength.clone());
            Box::new(s)
        }
        Err(e) => panic!("caller Hush did not load: {e}"),
    };
    let df: Box<dyn Stage> = Box::new(noise_engine::load_bundled_deep_filter().expect("caller DeepFilterNet"));
    let backend = dsp_core::SharedPreset::new(0);
    Chain {
        noise: noise_engine::build(noise_engine::NoiseEngineKind::RnNoise, None).expect("RNNoise"),
        bvc: Box::new(tse_engine::SpeakerBvcRouterStage::new(backend.clone(), hush, df)),
        studio: Box::new(studio_dsp::StudioStage::new(crate::shared::studio_preset_from_index(studio_preset))),
        shock: dsp_core::ShockGuard::new(),
        ceiling: dsp_core::OutputLimiter::new(),
        backend,
        strength,
        switches: std::array::from_fn(|_| dsp_core::SmoothSwitch::new()),
    }
}

#[derive(Clone, Copy, Debug)]
struct Combo {
    noise: bool,
    bvc: u8, // 0 off, 1 Hush, 2 DeepFilterNet
    studio: u8, // 0 off, 1 Natural, 2 Balanced, 3 Strong
    shock: bool,
}

impl Combo {
    fn name(&self) -> String {
        format!(
            "noise-{}_voices-{}_studio-{}_loud-{}",
            if self.noise { "on" } else { "off" },
            ["off", "hush", "deepfilter"][self.bvc as usize],
            ["off", "natural", "balanced", "strong"][self.studio as usize],
            if self.shock { "on" } else { "off" }
        )
    }
}

struct Result {
    lag_ms: usize,
    speech_kept_db: f32,
    noise_left_db: f32,
    envelope_match: f32,
    loud_peak_db: f32,
    peak_db: f32,
    bad_samples: usize,
    us_avg: f32,
    us_max: f32,
    dose_pct: f64,
}

/// One frame through the chain, as `engine::spawn_speaker_pipeline` runs it: noise, voices, [transcript tap],
/// studio, loud-sound protection + ceiling, each behind a switch that fades over one frame when it changes.
fn run_frame(c: &mut Chain, on: Combo, frame: &mut [f32]) {
    let [sw_noise, sw_bvc, sw_studio, sw_shock] = &mut c.switches;
    sw_noise.run(on.noise && on.bvc != 2, frame, |f| c.noise.process(f)); // as the engine: none under DeepFilterNet
    if on.bvc > 0 {
        c.backend.store(on.bvc);
    }
    sw_bvc.run(on.bvc > 0, frame, |f| c.bvc.process(f));
    sw_studio.run(on.studio > 0, frame, |f| c.studio.process(f));
    sw_shock.run(on.shock, frame, |f| {
        c.shock.process(f);
        c.ceiling.process(f);
    });
}

fn measure(t: &TestCall, assets: &Path, on: Combo, out_dir: Option<&Path>) -> Result {
    let mut c = chain(assets, on.studio.max(1));
    let mut meter = dsp_core::ExposureMeter::new();
    let frames = t.noisy.len() / FRAME_SAMPLES;
    let mut out = Vec::with_capacity(t.noisy.len());
    let (mut us_sum, mut us_max) = (0f64, 0f32);
    let mut frame = vec![0f32; FRAME_SAMPLES];
    for f in 0..frames {
        frame.copy_from_slice(&t.noisy[f * FRAME_SAMPLES..(f + 1) * FRAME_SAMPLES]);
        let s = Instant::now();
        run_frame(&mut c, on, &mut frame);
        meter.add_frame(&frame, None);
        let us = s.elapsed().as_secs_f32() * 1e6;
        us_sum += us as f64;
        us_max = us_max.max(us);
        out.extend_from_slice(&frame);
    }
    if let Some(dir) = out_dir {
        let _ = crate::wav::write_mono(&dir.join(format!("{}.wav", on.name())), RATE as u32, &out);
    }
    // Stages may delay the sound a little (DeepFilterNet looks ahead): compare 10 ms frame levels with the best lag.
    let level = |x: &[f32], f: usize| db(rms(&x[f * FRAME_SAMPLES..(f + 1) * FRAME_SAMPLES]));
    let lag = (0..40)
        .max_by_key(|&l| {
            let (mut sum, mut n) = (0f32, 0);
            for f in 0..frames - l {
                if t.speech[f] && !t.shock[f] {
                    sum -= (level(&t.clean, f) - level(&out, f + l)).abs();
                    n += 1;
                }
            }
            (sum / n.max(1) as f32 * 100.0) as i64
        })
        .unwrap_or(0);
    let (mut sp_in, mut sp_out, mut nz_in, mut nz_out) = (0f64, 0f64, 0f64, 0f64);
    let (mut a, mut b) = (Vec::new(), Vec::new());
    let mut loud_peak = 0f32;
    for f in 0..frames - lag {
        let near_shock = t.shock[f.saturating_sub(40)..(f + 40).min(frames)].iter().any(|&x| x);
        let o = &out[(f + lag) * FRAME_SAMPLES..(f + lag + 1) * FRAME_SAMPLES];
        let i = &t.noisy[f * FRAME_SAMPLES..(f + 1) * FRAME_SAMPLES];
        if t.shock[f] {
            loud_peak = loud_peak.max(o.iter().fold(0f32, |m, v| m.max(v.abs())));
        }
        if near_shock {
            continue;
        }
        let e = |x: &[f32]| x.iter().map(|v| (*v as f64) * (*v as f64)).sum::<f64>();
        if t.speech[f] {
            sp_in += e(&t.clean[f * FRAME_SAMPLES..(f + 1) * FRAME_SAMPLES]);
            sp_out += e(o);
            a.push(level(&t.clean, f));
            b.push(level(&out, f + lag));
        } else {
            nz_in += e(i);
            nz_out += e(o);
        }
    }
    let corr = {
        let n = a.len() as f32;
        let (ma, mb) = (a.iter().sum::<f32>() / n, b.iter().sum::<f32>() / n);
        let cov: f32 = a.iter().zip(&b).map(|(x, y)| (x - ma) * (y - mb)).sum();
        let va: f32 = a.iter().map(|x| (x - ma).powi(2)).sum();
        let vb: f32 = b.iter().map(|y| (y - mb).powi(2)).sum();
        cov / (va.sqrt() * vb.sqrt()).max(1e-9)
    };
    Result {
        lag_ms: lag * 10,
        speech_kept_db: 10.0 * (sp_out / sp_in.max(1e-12)).log10() as f32,
        noise_left_db: 10.0 * (nz_out / nz_in.max(1e-12)).log10() as f32,
        envelope_match: corr,
        loud_peak_db: db(loud_peak),
        peak_db: db(out.iter().fold(0f32, |m, v| m.max(v.abs()))),
        bad_samples: out.iter().filter(|v| !v.is_finite()).count(),
        us_avg: (us_sum / frames as f64) as f32,
        us_max,
        dose_pct: meter.totals().dose * 100.0,
    }
}

#[test]
#[ignore = "loads the models; run by hand (see the module docs)"]
fn speaker_check() {
    let dir = PathBuf::from(std::env::var("CS_SPEECH_DIR").expect("set CS_SPEECH_DIR"));
    let out_dir = std::env::var("CS_SPEAKER_OUT").ok().map(PathBuf::from);
    if let Some(d) = &out_dir {
        std::fs::create_dir_all(d).unwrap();
    }
    let assets = std::env::temp_dir().join("clearspeak-speaker-check");
    std::fs::create_dir_all(&assets).unwrap();
    crate::setup::ensure_bvc_assets_extracted(&assets).expect("BVC assets");
    let t = test_call(&dir, 30);
    if let Some(d) = &out_dir {
        let _ = crate::wav::write_mono(&d.join("_input_as_the_pc_receives_it.wav"), RATE as u32, &t.noisy);
        let _ = crate::wav::write_mono(&d.join("_clean_caller.wav"), RATE as u32, &t.clean);
    }
    println!(
        "\n{:<52} {:>5} {:>7} {:>7} {:>6} {:>7} {:>6} {:>5} {:>7} {:>7} {:>6}",
        "combination", "delay", "speech", "noise", "match", "loud", "peak", "NaN", "avg us", "max us", "dose%"
    );
    let mut problems = Vec::new();
    for noise in [false, true] {
        for bvc in 0..3u8 {
            for studio in 0..4u8 {
                for shock in [false, true] {
                    let on = Combo { noise, bvc, studio, shock };
                    let r = measure(&t, &assets, on, out_dir.as_deref());
                    println!(
                        "{:<52} {:>3}ms {:>6.1} {:>7.1} {:>6.2} {:>7.1} {:>6.1} {:>5} {:>7.0} {:>7.0} {:>6.2}",
                        on.name(), r.lag_ms, r.speech_kept_db, r.noise_left_db, r.envelope_match, r.loud_peak_db, r.peak_db, r.bad_samples,
                        r.us_avg, r.us_max, r.dose_pct
                    );
                    let n = on.name();
                    if r.bad_samples > 0 {
                        problems.push(format!("{n}: {} broken samples (NaN/inf)", r.bad_samples));
                    }
                    // DeepFilterNet trims the quiet ends of words, which lowers the 10 ms level match though the voice
                    // itself is the closest to the clean one; so a level drop is the measure, and the match is shown.
                    if r.speech_kept_db < -4.0 || r.envelope_match < 0.5 {
                        problems.push(format!("{n}: the caller's voice is damaged (level {:.1} dB, match {:.2})", r.speech_kept_db, r.envelope_match));
                    }
                    if shock && r.loud_peak_db > -6.0 + 0.5 {
                        problems.push(format!("{n}: loud sound not held down ({:.1} dBFS)", r.loud_peak_db));
                    }
                    if r.peak_db > 0.0 && (noise || bvc > 0 || studio > 0 || shock) {
                        problems.push(format!("{n}: clips ({:.1} dBFS)", r.peak_db));
                    }
                    if r.us_avg > 5000.0 {
                        problems.push(format!("{n}: too slow on average ({:.0} us of the 10 000 us per frame)", r.us_avg));
                    }
                }
            }
        }
    }
    // Caller strength (Hush): each level, with noise removal on.
    println!("\nCaller background-voice strength (Hush), noise removal off, studio off, loud-sound protection on:");
    for s in 0..3u8 {
        let mut c = chain(&assets, 1);
        c.strength.store(s);
        let on = Combo { noise: false, bvc: 1, studio: 0, shock: true };
        let mut out = Vec::new();
        let mut frame = vec![0f32; FRAME_SAMPLES];
        for f in 0..t.noisy.len() / FRAME_SAMPLES {
            frame.copy_from_slice(&t.noisy[f * FRAME_SAMPLES..(f + 1) * FRAME_SAMPLES]);
            run_frame(&mut c, on, &mut frame);
            out.extend_from_slice(&frame);
        }
        let sp: f32 = (0..out.len() / FRAME_SAMPLES).filter(|&f| t.speech[f] && !t.shock[f])
            .map(|f| rms(&out[f * FRAME_SAMPLES..(f + 1) * FRAME_SAMPLES]).powi(2)).sum();
        let nz: f32 = (0..out.len() / FRAME_SAMPLES).filter(|&f| !t.speech[f] && !t.shock[f])
            .map(|f| rms(&out[f * FRAME_SAMPLES..(f + 1) * FRAME_SAMPLES]).powi(2)).sum();
        println!("  strength {s} ({}): speech/noise {:.1} dB, broken samples {}", crate::ui_logic::nr_strength_name(s),
                 10.0 * (sp / nz.max(1e-12)).log10(), out.iter().filter(|v| !v.is_finite()).count());
        if out.iter().any(|v| !v.is_finite()) {
            problems.push(format!("strength {s}: broken samples"));
        }
    }
    // Switching while the call plays: every feature flips at its own pace (as an agent or the admin's rules do).
    println!("\nSwitching every feature on and off while the call plays:");
    let mut c = chain(&assets, 2);
    let mut frame = vec![0f32; FRAME_SAMPLES];
    let (mut worst_jump, mut prev_last, mut bad) = (0f32, 0f32, 0usize);
    let mut typical = Vec::new();
    let mut out = Vec::new();
    for f in 0..t.noisy.len() / FRAME_SAMPLES {
        let on = Combo { noise: (f / 50) % 2 == 0, bvc: ((f / 70) % 3) as u8, studio: ((f / 110) % 2) as u8 * 2, shock: (f / 130) % 2 == 0 };
        frame.copy_from_slice(&t.noisy[f * FRAME_SAMPLES..(f + 1) * FRAME_SAMPLES]);
        run_frame(&mut c, on, &mut frame);
        bad += frame.iter().filter(|v| !v.is_finite()).count();
        let jump = (frame[0] - prev_last).abs();
        if !t.shock[f] && !t.shock[f.saturating_sub(1)] {
            if f % 50 == 0 || f % 70 == 0 || f % 110 == 0 || f % 130 == 0 {
                worst_jump = worst_jump.max(jump);
            } else {
                typical.push(jump);
            }
        }
        prev_last = frame[FRAME_SAMPLES - 1];
        out.extend_from_slice(&frame);
    }
    typical.sort_by(|a, b| a.total_cmp(b));
    let p99 = typical[typical.len() * 99 / 100];
    println!("  broken samples {bad}; biggest step at a switch {:.3} (99% of ordinary steps are under {:.3})", worst_jump, p99);
    if let Some(d) = &out_dir {
        let _ = crate::wav::write_mono(&d.join("_switching_while_playing.wav"), RATE as u32, &out);
    }
    if bad > 0 {
        problems.push(format!("switching: {bad} broken samples"));
    }
    if worst_jump > 0.5 {
        problems.push(format!("switching: a click of {worst_jump:.2} at a switch"));
    }
    println!("\n{}", if problems.is_empty() { "No problems found.".to_string() } else { format!("PROBLEMS:\n  {}", problems.join("\n  ")) });
    assert!(problems.is_empty());
}
