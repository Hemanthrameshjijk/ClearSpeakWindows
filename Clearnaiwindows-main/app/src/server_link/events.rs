//! The bodies of the events the app sends (contract section 3). Pure functions, so the formats are tested here; the
//! engine calls [`super::outbox::add`] with them. Never in an event: caller names or numbers, window titles,
//! keystrokes, the license token.

use serde_json::{json, Value};

/// The names `call_log` gives the three licensed features' mic switches.
const NC: &str = "mic noise (RNNoise)";
const BVC: &str = "mic voices/noise (BVC/Hush)";
const ACCENT: &str = "accent";

pub fn call_summary(s: &crate::call_log::CallSummary) -> Value {
    let pct = |name: &str| s.features_pct.iter().find(|(n, _)| n == name).map(|(_, p)| *p);
    let value = |name: &str| s.values.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone()).unwrap_or_default();
    json!({
        "call_id": s.call_id,
        "start": s.start_ms,
        "end": s.end_ms,
        "duration_s": s.duration_s,
        "apps": s.apps,
        "features_pct": {"nc": pct(NC), "bvc": pct(BVC), "accent": pct(ACCENT),
                         // The speaker side (what the agent hears): how much of the call each was really working.
                         "call_audio": pct("caller audio"), "spk_nc": pct("caller noise"), "spk_bvc": pct("caller voices (BVC)"),
                         "spk_studio": pct("caller studio"), "echo": pct("echo removal"), "shock": pct("loud-sound protection")},
        "switches": s.switches,
        "accent_voice": value("accent voice"),
        "mic": value("microphone"),
    })
}

/// `call.quality` at call end. The latencies are the mic path's processing time per 10 ms frame over its recent
/// window (what the engine measures cheaply), `dropouts` the frames dropped plus capture gaps during the call, and
/// `accent_rtf` the accent's real-time factor at the end (only while the accent was on). Pure.
pub fn call_quality(call_id: &str, p: &dsp_core::Percentiles, dropouts: u64, accent_rtf: Option<f32>) -> Value {
    let ms = |ns: u64| (ns as f64 / 1e4).round() / 100.0;
    let mut v = json!({"call_id": call_id, "dropouts": dropouts});
    if p.sample_count > 0 {
        v["latency_p50_ms"] = json!(ms(p.p50_ns));
        v["latency_p95_ms"] = json!(ms(p.p95_ns));
        v["latency_p99_ms"] = json!(ms(p.p99_ns));
    }
    if let Some(r) = accent_rtf {
        v["accent_rtf"] = json!((r as f64 * 100.0).round() / 100.0);
    }
    v
}

/// The first number in a check's readable value ("-22 dB" -> -22, "0.4%" -> 0.4, "3 in 20 s" -> 3).
pub fn leading_number(text: &str) -> Option<f64> {
    let t = text.trim_start();
    let end = t.char_indices().find(|&(i, c)| !(c.is_ascii_digit() || c == '.' || (i == 0 && c == '-'))).map_or(t.len(), |(i, _)| i);
    t[..end].parse().ok()
}

/// The pre-shift check's result. `speech_db` is the voice level; `noise_db` how far the background is below it.
pub fn preshift(checks: &[crate::preshift::Check], verdict: crate::preshift::Verdict) -> Value {
    let get = |key: &str| checks.iter().find(|c| c.key == key);
    let num = |key: &str| get(key).and_then(|c| leading_number(&c.value));
    let accent_ready = get("speed").map(|c| c.verdict != crate::preshift::Verdict::Fail);
    json!({
        "verdict": verdict.word().to_lowercase(),
        "speech_db": num("speech"),
        "noise_db": num("noise").map(|snr| num("speech").map_or(-snr, |s| s - snr)),
        "clipping_pct": num("clip"),
        "bt_dropouts": num("dropouts"),
        "accent_ready": accent_ready,
    })
}

pub fn exposure(dose_pct: f32, listen_secs: f64, shocks: u64) -> Value {
    json!({"dose_pct": (dose_pct * 10.0).round() / 10.0, "listen_minutes": (listen_secs / 60.0).round(), "shocks_blocked": shocks})
}

pub fn perf(cpu_pct: f32, ram_mb: Option<u64>, lowend_step: u8) -> Value {
    json!({"cpu_pct": (cpu_pct * 10.0).round() / 10.0, "ram_mb": ram_mb, "lowend_step": lowend_step})
}

pub fn error(kind: &str, message: &str) -> Value {
    json!({"kind": kind, "message": message})
}

pub struct Inventory {
    pub os: String,
    pub cpu: String,
    pub ram_mb: Option<u64>,
    pub audio_devices: Vec<String>,
}

pub fn inventory(i: &Inventory) -> Value {
    let user = std::env::var("USERNAME").unwrap_or_default();
    let domain = std::env::var("USERDOMAIN").unwrap_or_default();
    json!({
        "hostname": super::enrol::hostname(),
        "windows_user": super::enrol::join_user(&domain, &user),
        "domain": domain,
        "os": i.os,
        "cpu": i.cpu,
        "ram_mb": i.ram_mb,
        "app_version": crate::online_license::APP_VERSION,
        "audio_devices": i.audio_devices,
        "timezone": std::env::var("TZ").unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preshift::{Check, Verdict};

    #[test]
    fn call_summary_has_the_contract_fields() {
        let s = crate::call_log::CallSummary {
            call_id: "c1".into(),
            start_ms: 1000,
            end_ms: 61_000,
            duration_s: 60,
            apps: vec!["ms-teams.exe".into()],
            features_pct: vec![(NC.into(), 100), (BVC.into(), 50), (ACCENT.into(), 0), ("monitor".into(), 0), ("caller audio".into(), 100),
                               ("caller noise".into(), 100), ("loud-sound protection".into(), 100), ("echo removal".into(), 40)],
            switches: vec![crate::call_log::Switch { name: "accent".into(), from: "on".into(), to: "off".into(), at_s: 5 }],
            values: vec![("accent voice".into(), "American male 2".into()), ("microphone".into(), "Headset".into())],
        };
        let v = call_summary(&s);
        assert_eq!(v["call_id"], "c1");
        assert_eq!(v["duration_s"], 60);
        assert_eq!(v["features_pct"], json!({"nc": 100, "bvc": 50, "accent": 0, "call_audio": 100, "spk_nc": 100, "spk_bvc": null,
                                             "spk_studio": null, "echo": 40, "shock": 100}), "the speaker side too; null = not measured");
        assert_eq!(v["switches"][0]["at_s"], 5);
        assert_eq!(v["accent_voice"], "American male 2");
        assert_eq!(v["mic"], "Headset");
        assert_eq!(v["apps"][0], "ms-teams.exe");
    }

    #[test]
    fn call_quality_has_the_contract_fields() {
        let p = dsp_core::Percentiles { p50_ns: 1_234_000, p95_ns: 2_500_000, p99_ns: 4_000_000, sample_count: 10, ..Default::default() };
        let v = call_quality("c1", &p, 3, Some(0.6543));
        assert_eq!(v["call_id"], "c1");
        assert_eq!(v["latency_p50_ms"], 1.23);
        assert_eq!(v["latency_p95_ms"], 2.5);
        assert_eq!(v["latency_p99_ms"], 4.0);
        assert_eq!(v["dropouts"], 3);
        assert_eq!(v["accent_rtf"], 0.65);
        let empty = call_quality("c2", &dsp_core::Percentiles::default(), 0, None);
        assert!(empty.get("latency_p50_ms").is_none() && empty.get("accent_rtf").is_none(), "nothing measured: left out");
    }

    #[test]
    fn preshift_reads_the_checks() {
        let c = |key: &str, value: &str, verdict| Check { key: key.into(), label: String::new(), value: value.into(), verdict, tip: String::new() };
        let checks = vec![
            c("speech", "-22 dB", Verdict::Pass),
            c("noise", "30 dB below your voice", Verdict::Pass),
            c("clip", "0.4%", Verdict::Warn),
            c("dropouts", "3 in 20 s", Verdict::Warn),
            c("speed", "60% busy", Verdict::Pass),
        ];
        let v = preshift(&checks, Verdict::Warn);
        assert_eq!(v["verdict"], "check");
        assert_eq!(v["speech_db"], -22.0);
        assert_eq!(v["noise_db"], -52.0);
        assert_eq!(v["clipping_pct"], 0.4);
        assert_eq!(v["bt_dropouts"], 3.0);
        assert_eq!(v["accent_ready"], true);
        assert_eq!(leading_number("abc"), None);
    }
}
