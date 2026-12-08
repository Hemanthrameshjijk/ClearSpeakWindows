//! Pure, platform-independent logic behind the tabbed window: tab list, header status chip, the three profiles,
//! transcript search/format helpers. Nothing here touches iced, the engine or the OS, so it is all unit-tested.

/// False in builds made with `--features no-voice-auto`: no "Auto voice" switch, and Auto is never on.
/// This build's accent engine (acc_conv) always speaks with the agent's own voice, so there is no Accent voice to
/// detect or pick: Auto voice, the voice list and My voice are not offered.
pub const VOICE_AUTO_OFFERED: bool = false;
/// The Accent voice list and My voice (see [`VOICE_AUTO_OFFERED`]).
pub const VOICE_CHOICE_OFFERED: bool = false;
/// The Accent voice picker: the male voices, then the female ones (`accent_onnx::MALE_VOICES`, `FEMALE_VOICES`;
/// labels from `VOICE_CHOICES`). "Auto" is a switch of its own; while it is on the picker is hidden
/// (`voice_picker_shown`), and switching it on listens to the voice from scratch.
pub const VOICE_PICKS: [&str; accent_onnx::VOICE_CHOICES.len()] = {
    let mut out = [""; accent_onnx::VOICE_CHOICES.len()];
    let (m, f) = (accent_onnx::MALE_VOICES, accent_onnx::FEMALE_VOICES);
    let mut i = 0;
    while i < m.len() {
        out[i] = accent_onnx::VOICE_CHOICES[m[i] as usize - 1];
        out[m.len() + i] = accent_onnx::VOICE_CHOICES[f[i] as usize - 1];
        i += 1;
    }
    out
};

/// What the picker shows as chosen.
pub fn voice_pick_label(s: &crate::settings::Settings) -> &'static str {
    accent_onnx::VOICE_CHOICES[(s.accent_voice_index() - 1) as usize]
}

/// The voice picker is shown only while Auto is off (Auto picks the voice itself) and My voice is off (it replaces
/// the American voice).
pub fn voice_picker_shown(s: &crate::settings::Settings) -> bool {
    VOICE_CHOICE_OFFERED && !(VOICE_AUTO_OFFERED && s.accent_voice_auto) && !s.accent_own_voice
}

/// My voice really replaces the American voice: switched on, and a recording saved for the signed-in person.
pub fn my_voice_in_use(s: &crate::settings::Settings, ready: bool) -> bool {
    s.accent_own_voice && ready
}

/// The line under the "My voice" switch.
pub fn my_voice_note(s: &crate::settings::Settings, ready: bool) -> String {
    match (ready, s.accent_own_voice) {
        (false, _) => "Record your voice once, hear it, then use it".into(),
        (true, true) => "Your own voice, with the American accent".into(),
        (true, false) => "Keeps your own voice; only the accent changes".into(),
    }
}

/// The record button's label.
pub fn my_voice_button(ready: bool) -> &'static str {
    if ready { "Record again" } else { "Record my voice" }
}

/// The voice Accent should use now (`0` = off): in Auto, the detected gender's voice with the chosen number, or the
/// chosen voice until something is detected.
pub fn accent_voice_now(s: &crate::settings::Settings, detected: Option<gender::Gender>) -> u8 {
    if !s.accent_on {
        return 0;
    }
    crate::voice_auto::auto_voice(s, detected).unwrap_or_else(|| s.accent_voice_index())
}

/// The line under the picker in Auto: what was detected (or that it is still listening). `confirmed` = the answer
/// comes from this session's speech; otherwise it is the one saved earlier, shown as such while the voice is checked.
pub fn voice_auto_note(
    s: &crate::settings::Settings,
    state: u8,
    detected: Option<gender::Gender>,
    confirmed: bool,
    own_in_use: bool,
) -> Option<String> {
    if !s.accent_voice_auto {
        return None;
    }
    if own_in_use {
        // The engine switches detection off while My voice is in use (it replaces the American voice).
        return Some("Not used while My voice is on".into());
    }
    let name = |g: gender::Gender| if g == gender::Gender::Male { "Male" } else { "Female" };
    let voice = |g: gender::Gender| accent_onnx::VOICE_CHOICES[(g.voice_like(s.accent_voice_index()) - 1) as usize];
    Some(match (detected, state) {
        (Some(g), _) if confirmed => format!("Detected: {} \u{2192} {}", name(g), voice(g)),
        (Some(g), gender::pipeline::S_LISTENING | gender::pipeline::S_LOADING) => {
            format!("Last time: {} \u{2192} {} (checking your voice\u{2026})", name(g), voice(g))
        }
        (Some(g), _) => format!("Last time: {} \u{2192} {}", name(g), voice(g)),
        (None, gender::pipeline::S_UNAVAILABLE) => "Voice detection unavailable: pick a voice".into(),
        (None, gender::pipeline::S_LISTENING | gender::pipeline::S_LOADING) => "Listening to your voice\u{2026}".into(),
        (None, _) if s.accent_on => "Voice detection not started yet".into(),
        (None, _) => "Detects your voice when Accent is on".into(),
    })
}

/// The "Detected voice" row shown under the Auto switch: `(value, decided)`. `decided` = this session's speech gave
/// the answer (shown in green); otherwise it is still listening or showing the answer saved last time.
pub fn voice_auto_detected(
    s: &crate::settings::Settings,
    state: u8,
    detected: Option<gender::Gender>,
    confirmed: bool,
    own_in_use: bool,
) -> Option<(String, bool)> {
    if !(VOICE_AUTO_OFFERED && s.accent_voice_auto) || own_in_use {
        return None;
    }
    let name = |g: gender::Gender| if g == gender::Gender::Male { "Male" } else { "Female" };
    let voice = |g: gender::Gender| accent_onnx::VOICE_CHOICES[(g.voice_like(s.accent_voice_index()) - 1) as usize];
    Some(match (detected, state) {
        (Some(g), _) if confirmed => (format!("{} \u{2192} {}", name(g), voice(g)), true),
        (Some(g), gender::pipeline::S_LISTENING | gender::pipeline::S_LOADING) => {
            (format!("{} \u{2192} {} (last time, checking\u{2026})", name(g), voice(g)), false)
        }
        (Some(g), _) => (format!("{} \u{2192} {} (last time)", name(g), voice(g)), false),
        (None, gender::pipeline::S_UNAVAILABLE) => ("Unavailable".into(), false),
        (None, gender::pipeline::S_LISTENING | gender::pipeline::S_LOADING) => ("Listening\u{2026}".into(), false),
        (None, _) if s.accent_on => ("Not started yet (press Re-detect)".into(), false),
        (None, _) => ("Not yet (turn Accent on)".into(), false),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Home,
    /// The built-in softphone (screen only for now).
    Phone,
    Microphone,
    CallAudio,
    Transcript,
    Recording,
    /// The CRM form of the call, filled live; its questions.
    CallForm,
    Devices,
    Advanced,
    /// Reached from the sidebar's profile entry; not in the navigation list.
    Profile,
}

impl Tab {
    pub const ALL: [Tab; 9] = [Tab::Home, Tab::Phone, Tab::Microphone, Tab::CallAudio, Tab::Transcript, Tab::Recording, Tab::CallForm, Tab::Devices, Tab::Advanced];

    pub const fn label(self) -> &'static str {
        match self {
            Tab::Home => "Home",
            Tab::Phone => "Phone",
            Tab::Microphone => "Microphone",
            Tab::CallAudio => "Call audio",
            Tab::Transcript => "Transcript",
            Tab::Recording => "Call recording",
            Tab::CallForm => "Call form",
            Tab::Devices => "Devices",
            Tab::Advanced => "Advanced",
            Tab::Profile => "Profile",
        }
    }
}

/// The one-word state shown next to the logo (and in the compact bar).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusChip {
    Muted,
    Paused,
    CallAudioNotSetUp,
    Protected,
}

impl StatusChip {
    pub const fn label(self) -> &'static str {
        match self {
            StatusChip::Muted => "Mic muted",
            StatusChip::Paused => "Paused",
            StatusChip::CallAudioNotSetUp => "Call audio not set up",
            StatusChip::Protected => "Protected",
        }
    }
}

/// Priority order: a muted mic beats everything, then "nothing is processing", then the call-audio warning.
/// `any_mic_stage_on`: at least one of noise / background voices / quiet-voice gate / studio / accent is on.
pub fn status_chip(mic_enabled: bool, any_mic_stage_on: bool, speaker_ready: bool) -> StatusChip {
    if !mic_enabled {
        StatusChip::Muted
    } else if !any_mic_stage_on {
        StatusChip::Paused
    } else if !speaker_ready {
        StatusChip::CallAudioNotSetUp
    } else {
        StatusChip::Protected
    }
}

/// A fixed combination of EXISTING switches (no new processing). Applied through the same message handlers the
/// individual controls use, so it persists and takes effect live. Accent is left as it is. The `Option` fields are
/// `None` for a profile that leaves that switch alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile {
    pub name: &'static str,
    pub noise: bool,
    pub voice_gate: bool,
    pub studio: bool,
    pub studio_preset: &'static str,
    pub bvc_backend: &'static str,
    pub echo: Option<bool>,
    pub transcript: Option<bool>,
    /// The whole speaker side (call audio).
    pub call_audio: Option<bool>,
    /// Every cleaning switch on the call path (caller noise, caller voices, caller studio).
    pub call_cleaning: Option<bool>,
    /// "Hear my processed mic" on the speakers.
    pub monitor: Option<bool>,
    /// Point the virtual microphone at "CABLE Input" when exactly one is installed (a one-time routing step, not
    /// something the profile keeps checking).
    pub cable_mic: bool,
}

/// - Default: everything that cleans the microphone on, the transcript off, call audio (and every call-path switch)
///   and the monitor off, and the
///   virtual microphone on the ClearSpeak driver (or CABLE Input when only that is there). Accent stays as it is.
/// - Office: quiet room, light touch - noise removal + Hush + Natural studio.
/// - Busy floor: many people talking nearby - adds the quiet-voice gate, studio off to save CPU.
/// - Presenting: you are the only voice that matters - noise removal + Hush + a fuller Balanced studio tone.
pub const PROFILES: [Profile; 4] = [
    Profile {
        name: "Default",
        noise: true,
        voice_gate: false,
        studio: true,
        studio_preset: "Natural",
        bvc_backend: "Hush",
        echo: Some(true),
        transcript: Some(false),
        call_audio: Some(false),
        call_cleaning: Some(false),
        monitor: Some(false),
        cable_mic: true,
    },
    Profile { name: "Office", noise: true, voice_gate: false, studio: true, studio_preset: "Natural", bvc_backend: "Hush", echo: None, transcript: None, call_audio: None, call_cleaning: None, monitor: None, cable_mic: false },
    Profile { name: "Busy floor", noise: true, voice_gate: true, studio: false, studio_preset: "Natural", bvc_backend: "Hush", echo: None, transcript: None, call_audio: None, call_cleaning: None, monitor: None, cable_mic: false },
    Profile { name: "Presenting", noise: true, voice_gate: false, studio: true, studio_preset: "Balanced", bvc_backend: "Hush", echo: None, transcript: None, call_audio: None, call_cleaning: None, monitor: None, cable_mic: false },
];

pub const PROFILE_NAMES: [&str; 4] = [PROFILES[0].name, PROFILES[1].name, PROFILES[2].name, PROFILES[3].name];

pub fn profile_by_name(name: &str) -> Option<&'static Profile> {
    PROFILES.iter().find(|p| p.name == name)
}

/// What the mic path is doing right now, for deciding whether a saved profile still describes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MicSnapshot {
    pub noise: bool,
    pub voice_gate: bool,
    pub studio: bool,
    pub studio_preset: &'static str,
    pub bvc_on: bool,
    pub bvc_backend: &'static str,
    pub echo: bool,
    pub transcript: bool,
    pub call_audio: bool,
    /// Any cleaning switch on the call path is on.
    pub call_cleaning: bool,
    pub monitor: bool,
    /// What the license allows. A profile cannot switch on what the license leaves out, so those switches are
    /// not compared (otherwise picking a profile on a limited license would fall straight back to "Custom").
    pub nc_allowed: bool,
    pub bvc_allowed: bool,
}

impl Profile {
    pub fn matches(&self, cur: &MicSnapshot) -> bool {
        let same = |want: Option<bool>, now: bool| want.map_or(true, |w| w == now);
        (!cur.nc_allowed || self.noise == cur.noise)
            && self.voice_gate == cur.voice_gate
            && self.studio == cur.studio
            && self.studio_preset == cur.studio_preset
            && (!cur.bvc_allowed || (cur.bvc_on && self.bvc_backend == cur.bvc_backend))
            && same(self.echo, cur.echo)
            && same(self.transcript, cur.transcript)
            && same(self.call_audio, cur.call_audio)
            && same(self.call_cleaning, cur.call_cleaning)
            && same(self.monitor, cur.monitor)
    }
}

/// The profile to show as selected: the saved one, but only while the switches still match it (change a switch by
/// hand and the picker goes back to its placeholder instead of claiming a profile that is no longer true).
pub fn active_profile(saved: &str, cur: &MicSnapshot) -> Option<&'static str> {
    profile_by_name(saved).filter(|p| p.matches(cur)).map(|p| p.name)
}

/// Noise reduction strengths of the mic path, in the order of `bvc_hush::STRENGTH_ATTEN_LIM_DB`.
pub const NR_STRENGTH_NAMES: [&str; 3] = ["Maximum", "Balanced", "Gentle"];

/// The label of a strength index (unknown indexes read as Maximum, which is what the engine uses for them).
pub fn nr_strength_name(strength: u8) -> &'static str {
    NR_STRENGTH_NAMES.get(strength as usize).copied().unwrap_or(NR_STRENGTH_NAMES[0])
}

pub fn nr_strength_from_name(name: &str) -> Option<u8> {
    NR_STRENGTH_NAMES.iter().position(|n| *n == name).map(|i| i as u8)
}

/// The note under the mic picker while a Bluetooth headset mic is in call mode: what the boost (in dB, 0 = off) does
/// for it, and what to try when words still get cut.
pub fn bluetooth_hint_text(boost_db: u8) -> String {
    let level = if boost_db > 0 {
        format!("Mic boost is adding +{boost_db} dB.")
    } else {
        "Your voice may be quiet: turn on Mic boost (about +12 dB).".to_string()
    };
    format!(
        "Bluetooth mic: call quality, and what you hear in the earbuds drops to call quality too. {level} If words get \
         cut, set Noise reduction to Gentle. Best sound: talk on the PC or USB mic and keep the earbuds for listening \
         (in Meet or Zoom pick the speaker \"Headphones\", not \"Headset\")."
    )
}

/// Quick choices next to the sensitivity slider: label and the gain in dB it sets.
pub const DISTANCE_NAMES: [&str; 3] = ["Close", "Normal", "Far"];

/// The label for a gain that matches a quick choice exactly; `None` (shown as "Custom") for any other slider value.
pub fn distance_name(gain_db: u8) -> Option<&'static str> {
    DISTANCE_NAMES.iter().copied().find(|n| distance_from_name(n) == Some(gain_db))
}

/// The gain in dB a quick choice sets.
pub fn distance_from_name(name: &str) -> Option<u8> {
    let i = DISTANCE_NAMES.iter().position(|n| *n == name)?;
    Some(dsp_core::distance_gain_db(i as u8) as u8)
}

/// Healthy raw mic peak for speech; the gain suggestions aim for it.
const TARGET_SPEECH_PEAK: f32 = 0.25;

/// How long "Set for my mic" listens, in Tick (250 ms) counts.
pub const CALIBRATION_TICKS: u32 = 20;

/// The gain (dB) for a measured voice: `speech_peak` is the raw mic peak while speaking normally (0..1, before any
/// gain). The gain brings it up to a healthy level, rounded to whole dB and limited to the slider's range. `None` when
/// nothing was heard (peak under 0.004), so a silent test never changes the setting.
pub fn gain_db_for_speech_peak(speech_peak: f32) -> Option<u8> {
    if speech_peak < 0.004 {
        return None;
    }
    let db = 20.0 * (TARGET_SPEECH_PEAK / speech_peak).log10();
    Some(db.round().clamp(0.0, dsp_core::MAX_GAIN_DB as f32) as u8)
}

/// Mic-distance test in progress: the loudest raw peaks seen so far (one per Tick) and how many Ticks are left.
#[derive(Debug, Clone, Default)]
pub struct Calibration {
    pub peaks: Vec<f32>,
    pub ticks_left: u32,
}

impl Calibration {
    pub fn start() -> Self {
        Self { peaks: Vec::new(), ticks_left: CALIBRATION_TICKS }
    }

    /// Record one Tick's raw peak. Returns the finished measurement (the level of the louder speech, i.e. the 80th
    /// percentile of the peaks, which ignores pauses) once the time is up.
    pub fn tick(&mut self, raw_peak: f32) -> Option<f32> {
        self.peaks.push(raw_peak);
        self.ticks_left = self.ticks_left.saturating_sub(1);
        if self.ticks_left > 0 {
            return None;
        }
        let mut sorted = self.peaks.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let i = ((sorted.len() as f32) * 0.8) as usize;
        Some(sorted[i.min(sorted.len() - 1)])
    }
}

/// Lines as `(time, "Agent: text")`: the side stays with the text in search, copy and export.
pub fn labelled_lines(lines: &[asr_onnx::pipeline::TranscriptLine]) -> Vec<(u32, String)> {
    lines.iter().map(|l| (l.at_secs, format!("{}: {}", l.side.label(), l.text))).collect()
}

/// Case-insensitive substring filter; an empty (or blank) query keeps every line.
pub fn filter_lines<'a>(lines: &'a [(u32, String)], query: &str) -> Vec<&'a (u32, String)> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return lines.iter().collect();
    }
    lines.iter().filter(|(_, t)| t.to_lowercase().contains(&q)).collect()
}

/// `[mm:ss] text` per line, the same shape the live transcript file uses.
pub fn format_transcript(lines: &[(u32, String)]) -> String {
    let mut out = String::new();
    for (secs, text) in lines {
        out.push_str(&format!("[{}] {}\n", asr_onnx::pipeline::fmt_time(*secs), text));
    }
    out
}

/// A problem the user should see right now (banner on every tab and in the collapsed bar) and that is also written
/// to the log once when it appears. `key` identifies the problem so it is logged once, not every tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alert {
    pub key: &'static str,
    pub text: String,
    /// A warning (yellow: something to fix when you can) rather than an error (red: something does not work).
    pub warn: bool,
}

impl Alert {
    fn bad(key: &'static str, text: impl Into<String>) -> Self {
        Self { key, text: text.into(), warn: false }
    }

    fn warn(key: &'static str, text: impl Into<String>) -> Self {
        Self { key, text: text.into(), warn: true }
    }
}

/// What the alert rules look at. Each field is only set when the matching feature is switched on.
#[derive(Debug, Default, Clone)]
pub struct AlertInput {
    /// Accent is on but fell back to the cleaned voice because the CPU could not keep up (worker real-time factor).
    pub accent_paused_rtf: Option<f32>,
    /// Accent is on but could not start (reason from the engine).
    pub accent_unavailable: Option<String>,
    /// Background voice removal is on but its model did not load.
    pub bvc_unavailable: bool,
    /// Background voice removal is on but stopped responding and was switched off for this session.
    pub bvc_stopped: bool,
    /// The last recording had a silent side: the reason and the fix (`call_recorder::side_fix`).
    pub recording_problem: Option<String>,
    /// Processing has been over its time budget for several seconds.
    pub cpu_struggling: bool,
    /// The window lost its connection to the background engine (it reconnects by itself).
    pub engine_disconnected: bool,
    /// Accent is on, the mic distance is still Close, and the last seconds of mic input were audible but quiet.
    pub mic_too_quiet: bool,
    /// The free trial is over and no valid license key is entered.
    pub license_needed: bool,
    /// The PC's clock is far behind the latest time ClearSpeak has seen.
    pub clock_wrong: bool,
    /// Today's listening exposure in percent of the daily limit, when the exposure meter is shown.
    pub exposure_pct: Option<f32>,
}

/// Headset loudness choices (dB SPL at full scale and full volume) for the exposure estimate.
pub const HEADSET_DB_NAMES: [&str; 5] = ["90 dB (quiet)", "95 dB", "100 dB (typical)", "105 dB", "110 dB (loud)"];
pub const HEADSET_DB_VALUES: [u8; 5] = [90, 95, 100, 105, 110];

pub fn headset_db_name(db: u8) -> &'static str {
    let i = HEADSET_DB_VALUES.iter().position(|&v| v >= db).unwrap_or(HEADSET_DB_VALUES.len() - 1);
    HEADSET_DB_NAMES[i]
}

pub fn headset_db_from_name(name: &str) -> Option<u8> {
    HEADSET_DB_NAMES.iter().position(|&n| n == name).map(|i| HEADSET_DB_VALUES[i])
}

/// How loud today has been, for the card: share of the daily limit and the loud sounds blocked.
pub fn exposure_line(dose_pct: f32, shocks: u64) -> String {
    let pct = dose_pct.max(0.0).round() as u32;
    match shocks {
        0 => format!("Ears today: {pct}% of the safe daily limit"),
        1 => format!("Ears today: {pct}% of the safe daily limit \u{00B7} 1 loud sound blocked"),
        n => format!("Ears today: {pct}% of the safe daily limit \u{00B7} {n} loud sounds blocked"),
    }
}

/// Exposure levels the card colours and alerts by.
pub const EXPOSURE_WARN_PCT: f32 = 80.0;
pub const EXPOSURE_LIMIT_PCT: f32 = 100.0;

/// Ticks (250 ms each) of mic input looked at before deciding the mic is too quiet for the accent.
pub const QUIET_WINDOW_TICKS: u32 = 40;

/// The loudness of the voice in a window of raw mic peaks (one per Tick), or `None` when nobody was speaking.
/// Speech is told apart from a steady noise floor by its swing: the loud peaks must stand well above the typical
/// (median) one. The 90th percentile ignores one-off clicks.
pub fn speech_level(peaks: &[f32]) -> Option<f32> {
    if peaks.is_empty() {
        return None;
    }
    let mut sorted = peaks.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = sorted[sorted.len() / 2];
    let voice = sorted[(sorted.len() * 9 / 10).min(sorted.len() - 1)];
    (voice >= 0.01 && voice >= median * 3.0).then_some(voice)
}

/// True when someone spoke during the window but the voice is much weaker than the gain set so far can bring up: the
/// signature of a far or earbud mic, where the accent model gets a weak voice.
pub fn mic_too_quiet_for_accent(peaks: &[f32], accent_on: bool, gain_db: u8) -> bool {
    accent_on
        && speech_level(peaks)
            .and_then(gain_db_for_speech_peak)
            .is_some_and(|needed| needed > gain_db.saturating_add(6))
}

/// Auto never goes above this; more than +18 dB mostly raises the noise (the slider still allows 30 for manual use).
pub const AUTO_MAX_DB: u8 = 18;

/// Auto sensitivity: the next gain for a voice measured at `voice_peak`. Moves toward the gain that gives a healthy
/// level, at most 3 dB at a time, and not at all when already within 2 dB (so it never hunts back and forth).
pub fn auto_gain_next(current_db: u8, voice_peak: f32) -> Option<u8> {
    let needed = (gain_db_for_speech_peak(voice_peak)? as i16).min(AUTO_MAX_DB as i16);
    let diff = needed - current_db as i16;
    if diff.abs() <= 2 {
        return None;
    }
    Some((current_db as i16 + diff.clamp(-3, 3)).clamp(0, dsp_core::MAX_GAIN_DB as i16) as u8)
}

/// Up to two capital letters for the avatar: first letters of the first and last word of the name ("?" when empty).
pub fn initials(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    let letters: Vec<char> = match words.as_slice() {
        [] => vec![],
        [one] => one.chars().take(1).collect(),
        [first, .., last] => first.chars().take(1).chain(last.chars().take(1)).collect(),
    };
    if letters.is_empty() {
        "?".to_string()
    } else {
        letters.iter().flat_map(|c| c.to_uppercase()).collect()
    }
}

/// A rough shape check only (something@something.something); the license key is what really identifies the owner.
pub fn email_looks_valid(email: &str) -> bool {
    let e = email.trim();
    match e.split_once('@') {
        Some((user, host)) => !user.is_empty() && host.contains('.') && !host.starts_with('.') && !host.ends_with('.') && !e.contains(' '),
        None => false,
    }
}

/// The one line shown under the name in the sidebar and on the Profile page.
pub fn license_line(status: &license::Status, now: u64) -> String {
    match status {
        license::Status::Licensed(p) => {
            let days = p.exp.saturating_sub(now).div_ceil(86_400);
            match days {
                1 => format!("Licensed to {}: expires tomorrow", p.name),
                d if d <= 14 => format!("Licensed to {}: {d} days left", p.name),
                _ => format!("Licensed to {}", p.name),
            }
        }
        license::Status::Ended => "License ended: sign in again".to_string(),
        license::Status::SignIn => "Not signed in".to_string(),
    }
}

pub fn alerts(i: &AlertInput) -> Vec<Alert> {
    let mut out = Vec::new();
    if i.mic_too_quiet {
        out.push(Alert::warn(
            "mic-quiet",
            "Your microphone is quiet, so the accent will sound worse. Raise Mic sensitivity, or tap Set for my mic and speak for 5 seconds.",
        ));
    }
    if i.clock_wrong {
        out.push(Alert::bad("clock", "The date and time on this PC look wrong, so the license cannot be checked. Set the correct date and time."));
    }
    if i.license_needed {
        out.push(Alert::bad("license", "You are not signed in, or your license has ended. Open ClearSpeak and sign in with the license from your admin."));
    }
    if i.engine_disconnected {
        out.push(Alert::bad(
            "engine-disconnected",
            "Lost contact with the ClearSpeak background engine. Reconnecting; audio keeps running if the engine is still alive.",
        ));
    }
    if i.bvc_unavailable {
        out.push(Alert::bad(
            "bvc-unavailable",
            "Background voice removal could not start, so other voices are not being removed. Fix: restart ClearSpeak; if it stays, pick another Background voices engine.",
        ));
    }
    if i.bvc_stopped {
        out.push(Alert::bad("bvc-stopped", "Background voice removal stopped responding and is off for this session. Restart ClearSpeak to fix it."));
    }
    if let Some(rtf) = i.accent_paused_rtf {
        out.push(Alert::warn(
            "accent-paused",
            format!("Accent is paused: this PC cannot keep up (load {rtf:.2}). You are heard in your own voice. Switch off Transcript or close other apps."),
        ));
    }
    if let Some(reason) = &i.accent_unavailable {
        out.push(Alert::bad("accent-unavailable", format!("Accent could not start: {reason}. Fix: restart ClearSpeak; if it stays, try Low CPU mode.")));
    }
    if let Some(pct) = i.exposure_pct {
        if pct >= EXPOSURE_LIMIT_PCT {
            out.push(Alert::bad(
                "exposure-limit",
                format!("Your ears have reached today's safe listening limit ({pct:.0}%). Lower the volume now and take a break from the headset when you can."),
            ));
        } else if pct >= EXPOSURE_WARN_PCT {
            out.push(Alert::warn(
                "exposure-warn",
                format!("You have used {pct:.0}% of today's safe listening limit. Lower the volume a little, or take a short break."),
            ));
        }
    }
    if i.cpu_struggling {
        out.push(Alert::warn("cpu", "This PC is struggling; audio may crackle. Turn on Save CPU automatically in Advanced, or try Low CPU mode."));
    }
    if let Some(text) = &i.recording_problem {
        out.push(Alert::warn("recording-side", text.clone()));
    }
    out
}

/// An engine warning reads "Title - details": the title is shown in bold and the details below it, starting with a
/// capital. A warning without " - " is all details.
pub fn split_warning(w: &str) -> (Option<&str>, String) {
    let (title, rest) = match w.split_once(" - ") {
        Some((a, b)) => (Some(a), b),
        None => (None, w),
    };
    let mut chars = rest.chars();
    let rest = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    };
    (title, rest)
}

/// The password that opens the full window from the quick panel. It keeps casual clicks out of the advanced
/// settings; it is not a security boundary (it sits in the binary).
const SETTINGS_PASSWORD: &str = "AdminLemonpeak";

pub fn settings_password_ok(input: &str) -> bool {
    input == SETTINGS_PASSWORD
}

/// With the Admin Server's own password (`hash` from the policy) only that one opens the full window; without one (or
/// a hash this version cannot read) the built-in password does.
pub fn settings_password_ok_with(input: &str, hash: &str) -> bool {
    crate::server_link::policy::password_matches(hash, input).unwrap_or_else(|| settings_password_ok(input))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_note_tells_a_saved_answer_from_a_detected_one() {
        use gender::pipeline::{S_LISTENING, S_OFF};
        use gender::Gender::{Female, Male};
        let mut s = crate::settings::Settings::default();
        s.accent_voice = 2;
        s.accent_voice_auto = true;
        let note = |state, g, confirmed| voice_auto_note(&s, state, g, confirmed, false).unwrap();
        assert_eq!(note(S_LISTENING, Some(Male), false), "Last time: Male \u{2192} American male 2 (checking your voice\u{2026})");
        assert_eq!(note(S_OFF, Some(Male), false), "Last time: Male \u{2192} American male 2");
        assert_eq!(note(S_LISTENING, Some(Female), true), "Detected: Female \u{2192} American female 2");
        assert_eq!(note(S_LISTENING, None, false), "Listening to your voice\u{2026}");
        s.accent_voice_auto = false;
        assert_eq!(voice_auto_note(&s, S_LISTENING, Some(Male), true, false), None, "hand-picked voice: no note");
    }

    #[test]
    fn the_detected_row_names_the_gender_and_the_voice() {
        use gender::pipeline::{S_LISTENING, S_OFF};
        use gender::Gender::{Female, Male};
        let mut s = crate::settings::Settings::default();
        s.accent_voice = 2;
        s.accent_voice_auto = true;
        if !VOICE_AUTO_OFFERED {
            assert_eq!(voice_auto_detected(&s, S_LISTENING, Some(Male), true, false), None);
            return;
        }
        let row = |s: &crate::settings::Settings, state, g, confirmed| voice_auto_detected(s, state, g, confirmed, false).unwrap();
        assert_eq!(row(&s, S_LISTENING, Some(Female), true), ("Female \u{2192} American female 2".into(), true));
        assert_eq!(row(&s, S_OFF, Some(Male), true), ("Male \u{2192} American male 2".into(), true));
        assert_eq!(row(&s, S_OFF, Some(Male), false), ("Male \u{2192} American male 2 (last time)".into(), false));
        assert_eq!(row(&s, S_LISTENING, None, false), ("Listening\u{2026}".into(), false));
        s.accent_on = true;
        assert_eq!(row(&s, S_OFF, None, false), ("Not started yet (press Re-detect)".into(), false));
        s.accent_on = false;
        assert_eq!(row(&s, S_OFF, None, false), ("Not yet (turn Accent on)".into(), false));
        s.accent_voice_auto = false;
        assert_eq!(voice_auto_detected(&s, S_LISTENING, Some(Male), true, false), None, "Auto off: no row");
        // My voice in use: detection is off in the engine, so no stuck "Not started yet" / Re-detect row.
        s.accent_voice_auto = true;
        s.accent_on = true;
        assert_eq!(voice_auto_detected(&s, S_OFF, None, false, true), None);
        assert_eq!(voice_auto_note(&s, S_OFF, None, false, true).as_deref(), Some("Not used while My voice is on"));
        s.accent_own_voice = true;
        assert!(my_voice_in_use(&s, true) && !my_voice_in_use(&s, false), "needs the switch and a recording");
    }

    #[test]
    fn this_build_never_shows_a_voice_list() {
        // acc_conv keeps the agent's own voice: no list, whatever an older build saved.
        let mut s = crate::settings::Settings::default();
        assert!(!VOICE_AUTO_OFFERED && !VOICE_CHOICE_OFFERED);
        for (auto, own) in [(false, false), (true, false), (false, true), (true, true)] {
            s.accent_voice_auto = auto;
            s.accent_own_voice = own;
            assert!(!voice_picker_shown(&s), "auto {auto} own {own}");
        }
    }

    #[test]
    fn the_voice_list_is_hidden_while_auto_picks_the_voice() {
        let mut s = crate::settings::Settings::default();
        s.accent_voice = 5;
        s.accent_voice_auto = true;
        assert_eq!(voice_picker_shown(&s), VOICE_CHOICE_OFFERED && !VOICE_AUTO_OFFERED, "Auto on: no list (unless this build has no Auto)");
        s.accent_voice_auto = false;
        assert_eq!(voice_picker_shown(&s), VOICE_CHOICE_OFFERED, "Auto off: pick a voice (if this build offers a choice)");
        assert_eq!(voice_pick_label(&s), "American female 2");
        assert_eq!(VOICE_PICKS.len(), accent_onnx::VOICE_CHOICES.len(), "only real voices in the list; Auto is a switch");
        assert!(VOICE_PICKS.iter().all(|p| accent_onnx::VOICE_CHOICES.contains(p)), "{VOICE_PICKS:?}");
        assert_eq!((VOICE_PICKS[0], VOICE_PICKS[5]), ("American male 1", "American female 1"), "males first, then females");
        s.accent_own_voice = true;
        assert!(!voice_picker_shown(&s), "My voice on: it replaces the American voice, no list");
    }

    #[test]
    fn my_voice_says_what_to_do_next() {
        let mut s = crate::settings::Settings::default();
        assert_eq!(my_voice_note(&s, false), "Record your voice once, hear it, then use it");
        assert_eq!(my_voice_note(&s, true), "Keeps your own voice; only the accent changes");
        s.accent_own_voice = true;
        assert_eq!(my_voice_note(&s, true), "Your own voice, with the American accent");
        assert_eq!(my_voice_button(false), "Record my voice");
        assert_eq!(my_voice_button(true), "Record again");
    }

    #[test]
    fn auto_gain_moves_toward_the_needed_gain_in_small_steps_and_does_not_hunt() {
        // A voice at 0.025 needs 20 dB.
        assert_eq!(auto_gain_next(0, 0.025), Some(3));
        assert_eq!(auto_gain_next(18, 0.025), None, "within 2 dB: leave it alone");
        assert_eq!(auto_gain_next(21, 0.025), Some(18), "Auto stops at 18 dB");
        assert_eq!(auto_gain_next(18, 0.01), None, "needs 28 dB but Auto is capped at 18");
        assert_eq!(auto_gain_next(29, 0.25), Some(26), "a louder voice lowers the gain, 3 dB at a time");
        assert_eq!(auto_gain_next(0, 0.5), None, "never below zero");
        assert_eq!(auto_gain_next(10, 0.0), None, "no voice measured: unchanged");
        let mut db = 0u8;
        for _ in 0..20 {
            if let Some(n) = auto_gain_next(db, 0.025) {
                db = n;
            }
        }
        assert_eq!(db, 18, "settles within 2 dB of the needed 20");
    }

    #[test]
    fn avatar_initials_and_email_shape() {
        assert_eq!(initials("Asha Rao"), "AR");
        assert_eq!(initials("  asha  mary  rao "), "AR", "first and last word");
        assert_eq!(initials("Asha"), "A");
        assert_eq!(initials(""), "?");
        assert_eq!(initials("   "), "?");
        assert!(email_looks_valid("asha@example.com"));
        for bad in ["", "asha", "asha@", "@example.com", "asha@example", "a b@example.com", "asha@.com"] {
            assert!(!email_looks_valid(bad), "{bad:?}");
        }
    }

    #[test]
    fn license_line_says_who_and_how_long() {
        let p = |exp| license::Payload { v: 1, lid: "l".into(), org: "o".into(), uid: "u".into(), email: String::new(), orgname: String::new(), name: "Asha".into(), dev: vec![], min: 2, feat: vec![], iat: 0, exp, oc: vec![] };
        let day = 86_400;
        assert_eq!(license_line(&license::Status::Licensed(p(100 * day)), 0), "Licensed to Asha");
        assert_eq!(license_line(&license::Status::Licensed(p(5 * day)), 0), "Licensed to Asha: 5 days left");
        assert_eq!(license_line(&license::Status::Licensed(p(day)), 0), "Licensed to Asha: expires tomorrow");
        assert!(license_line(&license::Status::Ended, 0).contains("sign in"));
        assert_eq!(license_line(&license::Status::SignIn, 0), "Not signed in");
        let needed = AlertInput { license_needed: true, ..Default::default() };
        assert!(alerts(&needed).iter().any(|a| a.key == "license"));
    }

    #[test]
    fn noise_reduction_strengths_round_trip_and_unknown_means_maximum() {
        for (i, name) in NR_STRENGTH_NAMES.iter().enumerate() {
            assert_eq!(nr_strength_from_name(name), Some(i as u8));
            assert_eq!(nr_strength_name(i as u8), *name);
        }
        assert_eq!(nr_strength_from_name("Nope"), None);
        assert_eq!(nr_strength_name(9), "Maximum");
        assert!(bluetooth_hint_text(12).contains("Mic boost is adding +12 dB."));
        assert!(bluetooth_hint_text(0).contains("turn on Mic boost"));
    }

    #[test]
    fn speech_level_ignores_a_steady_noise_floor() {
        assert_eq!(speech_level(&vec![0.02f32; 40]), None);
        let speech: Vec<f32> = (0..40).map(|i| if i % 4 == 0 { 0.03 } else { 0.005 }).collect();
        assert_eq!(speech_level(&speech), Some(0.03));
    }

    #[test]
    fn quiet_mic_warning_needs_accent_on_close_distance_and_audible_but_weak_sound() {
        // Speech at 0.03 over a floor of 0.005: 10 quiet ticks in 40.
        let quiet_speech: Vec<f32> = (0..40).map(|i| if i % 4 == 0 { 0.03 } else { 0.005 }).collect();
        assert!(mic_too_quiet_for_accent(&quiet_speech, true, 0));
        assert!(!mic_too_quiet_for_accent(&quiet_speech, false, 0), "accent off: no warning");
        assert!(!mic_too_quiet_for_accent(&quiet_speech, true, 18), "gain already raised enough");
        let noise_floor = vec![0.02f32; 40];
        assert!(!mic_too_quiet_for_accent(&noise_floor, true, 0), "steady noise without speech is not a quiet voice");
        assert!(!mic_too_quiet_for_accent(&[0.0; 40], true, 0), "silence is not a quiet mic");
        let healthy: Vec<f32> = (0..40).map(|i| if i % 4 == 0 { 0.4 } else { 0.01 }).collect();
        assert!(!mic_too_quiet_for_accent(&healthy, true, 0), "healthy level");
        let on = AlertInput { mic_too_quiet: true, ..Default::default() };
        assert!(alerts(&on).iter().any(|a| a.key == "mic-quiet"));
    }

    #[test]
    fn quiet_voices_get_more_gain_and_silence_changes_nothing() {
        assert_eq!(gain_db_for_speech_peak(0.0), None);
        assert_eq!(gain_db_for_speech_peak(0.25), Some(0));
        assert_eq!(gain_db_for_speech_peak(0.5), Some(0), "never below zero");
        assert_eq!(gain_db_for_speech_peak(0.025), Some(20));
        assert_eq!(gain_db_for_speech_peak(0.005), Some(30), "limited to the slider's range");
    }

    #[test]
    fn quick_choices_set_known_gains_and_other_values_are_custom() {
        assert_eq!(distance_from_name("Close"), Some(0));
        assert_eq!(distance_from_name("Normal"), Some(9));
        assert_eq!(distance_from_name("Far"), Some(18));
        assert_eq!(distance_name(9), Some("Normal"));
        assert_eq!(distance_name(11), None, "an in-between slider value is Custom");
        assert_eq!(distance_from_name("Nope"), None);
    }

    #[test]
    fn calibration_reports_the_speech_level_after_its_time_and_ignores_pauses() {
        let mut c = Calibration::start();
        let mut result = None;
        for i in 0..CALIBRATION_TICKS {
            // Speaking at 0.05 for most of the time, with pauses at 0.001.
            let peak = if i % 4 == 0 { 0.001 } else { 0.05 };
            result = c.tick(peak);
            if i + 1 < CALIBRATION_TICKS {
                assert!(result.is_none(), "not done before the time is up");
            }
        }
        let level = result.expect("done after the full time");
        assert!((level - 0.05).abs() < 1e-6, "pauses must not pull the level down, got {level}");
        assert_eq!(gain_db_for_speech_peak(level), Some(14));
    }

    #[test]
    fn only_the_exact_password_opens_settings() {
        assert!(settings_password_ok("AdminLemonpeak"));
        for bad in ["", "12345", "adminlemonpeak", " AdminLemonpeak", "AdminLemonpeak ", "AdminLemon"] {
            assert!(!settings_password_ok(bad), "{bad:?} must not unlock");
        }
    }

    #[test]
    fn the_admin_servers_password_replaces_the_built_in_one() {
        let h = "pbkdf2-sha256$1000$MDEyMzQ1Njc4OWFiY2RlZg$DLVY3VnF6r-cnIydSdx5k1tkmszjc6t87lXSR7APuz4";
        assert!(settings_password_ok_with("Shift-Lead#2026", h));
        assert!(!settings_password_ok_with("AdminLemonpeak", h), "the built-in password no longer opens it");
        assert!(settings_password_ok_with("AdminLemonpeak", ""));
        assert!(!settings_password_ok_with("Shift-Lead#2026", ""));
        // Made by the Admin Server itself (licsrv.agent2.policy.hash_app_password, 100000 rounds).
        let server = "pbkdf2-sha256$100000$jByCQQXQ1GFfaHAA_GpApg$wtqoqxv1FftgG1qdMN0o0kHMWxb6KBJ5FuJqvmcISKg";
        assert!(settings_password_ok_with("Shift-Lead#2026", server));
        assert!(!settings_password_ok_with("Shift-Lead#2027", server));
    }

    #[test]
    fn chip_priority_is_muted_then_paused_then_call_audio_then_protected() {
        assert_eq!(status_chip(false, true, true), StatusChip::Muted);
        assert_eq!(status_chip(false, false, false), StatusChip::Muted);
        assert_eq!(status_chip(true, false, true), StatusChip::Paused);
        assert_eq!(status_chip(true, false, false), StatusChip::Paused);
        assert_eq!(status_chip(true, true, false), StatusChip::CallAudioNotSetUp);
        assert_eq!(status_chip(true, true, true), StatusChip::Protected);
    }

    #[test]
    fn chip_labels_match_the_prototype() {
        assert_eq!(StatusChip::Protected.label(), "Protected");
        assert_eq!(StatusChip::Muted.label(), "Mic muted");
        assert_eq!(StatusChip::Paused.label(), "Paused");
        assert_eq!(StatusChip::CallAudioNotSetUp.label(), "Call audio not set up");
    }

    #[test]
    fn every_profile_uses_names_the_real_handlers_accept() {
        for p in PROFILES {
            assert!(crate::shared::studio_preset_from_name(p.studio_preset).is_some(), "{}", p.name);
            assert!(tse_engine::BvcBackend::ALL.iter().any(|b| b.name() == p.bvc_backend), "{}", p.name);
            assert!(profile_by_name(p.name).is_some());
        }
        assert_eq!(PROFILE_NAMES, ["Default", "Office", "Busy floor", "Presenting"]);
    }

    #[test]
    fn profiles_are_distinct() {
        for i in 0..PROFILES.len() {
            for j in i + 1..PROFILES.len() {
                assert_ne!(PROFILES[i], PROFILES[j], "{} vs {}", PROFILES[i].name, PROFILES[j].name);
            }
        }
    }

    fn snapshot_of(p: &Profile) -> MicSnapshot {
        MicSnapshot {
            noise: p.noise,
            voice_gate: p.voice_gate,
            studio: p.studio,
            studio_preset: p.studio_preset,
            bvc_on: true,
            bvc_backend: p.bvc_backend,
            echo: p.echo.unwrap_or(true),
            transcript: p.transcript.unwrap_or(false),
            call_audio: p.call_audio.unwrap_or(false),
            call_cleaning: p.call_cleaning.unwrap_or(false),
            monitor: p.monitor.unwrap_or(false),
            nc_allowed: true,
            bvc_allowed: true,
        }
    }

    #[test]
    fn default_profile_turns_cleaning_on_and_everything_else_off() {
        let d = profile_by_name("Default").unwrap();
        assert!(d.noise && d.studio && d.echo == Some(true) && d.cable_mic);
        assert_eq!((d.transcript, d.call_audio, d.call_cleaning, d.monitor), (Some(false), Some(false), Some(false), Some(false)));
        let mut cur = snapshot_of(d);
        assert_eq!(active_profile("Default", &cur), Some("Default"));
        cur.call_audio = true; // call audio switched on by hand: no longer the Default profile
        assert_eq!(active_profile("Default", &cur), None);
        cur.call_audio = false;
        cur.call_cleaning = true; // a caller-cleaning switch turned on by hand
        assert_eq!(active_profile("Default", &cur), None);
        cur.call_cleaning = false;
        cur.transcript = true;
        assert_eq!(active_profile("Default", &cur), None);
    }

    #[test]
    fn profiles_that_leave_a_switch_alone_ignore_it() {
        let office = profile_by_name("Office").unwrap();
        let mut cur = snapshot_of(office);
        cur.transcript = true;
        cur.call_audio = true;
        cur.echo = false;
        assert_eq!(active_profile("Office", &cur), Some("Office"));
    }

    #[test]
    fn saved_profile_is_shown_only_while_it_still_matches() {
        let office = profile_by_name("Office").unwrap();
        let mut cur = snapshot_of(office);
        assert_eq!(active_profile("Office", &cur), Some("Office"));
        cur.voice_gate = true;
        assert_eq!(active_profile("Office", &cur), None);
        assert_eq!(active_profile("", &snapshot_of(office)), None);
        assert_eq!(active_profile("Nope", &snapshot_of(office)), None);
        let mut bvc_off = snapshot_of(office);
        bvc_off.bvc_on = false;
        assert_eq!(active_profile("Office", &bvc_off), None);
    }

    #[test]
    fn a_profile_still_shows_when_the_license_leaves_noise_and_voices_out() {
        let d = profile_by_name("Default").unwrap();
        let mut cur = snapshot_of(d);
        (cur.noise, cur.bvc_on, cur.nc_allowed, cur.bvc_allowed) = (false, false, false, false);
        assert_eq!(active_profile("Default", &cur), Some("Default"));
        cur.call_audio = true;
        assert_eq!(active_profile("Default", &cur), None, "switches the license allows still count");
    }

    #[test]
    fn transcript_filter_is_case_insensitive_and_blank_keeps_all() {
        let lines = vec![(1, "Hello World".to_string()), (2, "second line".to_string()), (3, "HELLO again".to_string())];
        assert_eq!(filter_lines(&lines, "").len(), 3);
        assert_eq!(filter_lines(&lines, "   ").len(), 3);
        let hits = filter_lines(&lines, "hello");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[1].0, 3);
        assert!(filter_lines(&lines, "zzz").is_empty());
    }

    #[test]
    fn exported_and_searched_lines_keep_who_said_them() {
        use asr_onnx::pipeline::{Side, TranscriptLine};
        let lines = [
            TranscriptLine { at_secs: 12, side: Side::Agent, text: "how can i help".into() },
            TranscriptLine { at_secs: 15, side: Side::Caller, text: "my internet is down".into() },
        ];
        let l = labelled_lines(&lines);
        assert_eq!(format_transcript(&l), "[00:12] Agent: how can i help
[00:15] Caller: my internet is down
");
        assert_eq!(filter_lines(&l, "caller").len(), 1, "search finds a side");
    }

    #[test]
    fn transcript_format_is_one_timestamped_line_each() {
        let lines = vec![(5, "a".to_string()), (65, "b".to_string())];
        let out = format_transcript(&lines);
        assert_eq!(out.lines().count(), 2);
        assert!(out.lines().next().unwrap().ends_with("] a"));
        assert!(out.ends_with("b\n"));
        assert_eq!(format_transcript(&[]), "");
    }

    #[test]
    fn alerts_are_empty_when_all_is_well_and_one_per_problem_otherwise() {
        assert!(alerts(&AlertInput::default()).is_empty());
        let a = alerts(&AlertInput { accent_paused_rtf: Some(0.93), bvc_stopped: true, ..Default::default() });
        let keys: Vec<_> = a.iter().map(|x| x.key).collect();
        assert_eq!(keys, vec!["bvc-stopped", "accent-paused"]);
        assert!(a[1].text.contains("0.93"));
    }

    #[test]
    fn warnings_split_into_a_bold_title_and_capitalised_details() {
        let (t, r) = split_warning("No speaker-source device selected - incoming call audio is off.");
        assert_eq!(t, Some("No speaker-source device selected"));
        assert_eq!(r, "Incoming call audio is off.");
        let (t, r) = split_warning("plain warning");
        assert_eq!((t, r.as_str()), (None, "Plain warning"));
        assert_eq!(split_warning("").1, "");
    }

    #[test]
    fn exposure_alerts_start_at_80_and_change_at_100() {
        assert!(alerts(&AlertInput { exposure_pct: Some(79.0), ..Default::default() }).is_empty());
        assert_eq!(alerts(&AlertInput { exposure_pct: Some(80.0), ..Default::default() })[0].key, "exposure-warn");
        assert_eq!(alerts(&AlertInput { exposure_pct: Some(130.0), ..Default::default() })[0].key, "exposure-limit");
        assert!(alerts(&AlertInput { exposure_pct: None, ..Default::default() }).is_empty());
    }

    #[test]
    fn exposure_line_and_headset_names() {
        assert_eq!(exposure_line(42.4, 0), "Ears today: 42% of the safe daily limit");
        assert!(exposure_line(10.0, 3).ends_with("3 loud sounds blocked"));
        assert_eq!(headset_db_name(100), "100 dB (typical)");
        assert_eq!(headset_db_name(97), "100 dB (typical)");
        assert_eq!(headset_db_from_name("95 dB"), Some(95));
    }
}
