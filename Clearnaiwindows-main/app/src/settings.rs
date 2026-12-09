//! Persisted GUI settings: the 6 stage toggles plus the two user-chosen
//! virtual-device ids (see `docs/VIRTUAL_DEVICES.md` for why there are two
//! separate device roles, each requiring its own selection).
//!
//! Everything in this file is pure, portable Rust (serde + one environment
//! variable read) - no OS audio calls, so it builds and its tests run
//! identically on Linux and Windows. Only the *path* it resolves
//! (`%LOCALAPPDATA%\ClearSpeak\settings.json`) is Windows-shaped; on a
//! platform without `LOCALAPPDATA` set, persistence is simply skipped and
//! defaults are used - never a crash.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// The phone's contact groups, in the order the Contacts panel shows them.
pub const CONTACT_GROUPS: [&str; 3] = ["Supervisors", "Queues", "My team"];

/// One phone contact. `group` is one of [`CONTACT_GROUPS`] (anything else shows under "My team").
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(from = "ContactWire")]
pub struct PhoneContact {
    pub name: String,
    pub number: String,
    pub group: String,
}

/// How contacts were written: `[name, number]` before groups, an object since.
#[derive(Deserialize)]
#[serde(untagged)]
enum ContactWire {
    Pair(String, String),
    Full {
        name: String,
        number: String,
        #[serde(default)]
        group: String,
    },
}

impl From<ContactWire> for PhoneContact {
    fn from(w: ContactWire) -> Self {
        match w {
            ContactWire::Pair(name, number) => PhoneContact { name, number, group: CONTACT_GROUPS[2].into() },
            ContactWire::Full { name, number, group } => PhoneContact { name, number, group },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Settings {
    /// "RNNoise (between Mic and Virtual Mic)" - default ON.
    pub mic_noise_on: bool,
    /// "Voice Gate (suppress quiet background voices)" - a cheap, real-time
    /// volume-based alternative to full speaker-targeted extraction (see
    /// `dsp_core::VoiceGateStage`'s docs); default OFF, since it's a new,
    /// unvalidated-against-real-hardware feature that changes what the
    /// user hears in a way the existing, already-tuned stages don't -
    /// `#[serde(default)]` so an existing `settings.json` without this key
    /// still deserializes cleanly, defaulting to the same off behavior.
    #[serde(default)]
    pub mic_voice_gate_on: bool,
    /// "BVC (after Noise)" - default ON *if BVC is available at startup*;
    /// forced off (and the GUI toggle disabled) otherwise. This stored value
    /// is the user's preference and is honored again next launch if BVC
    /// becomes available.
    pub mic_bvc_on: bool,
    /// "Studio" - default ON.
    pub mic_studio_on: bool,
    /// Mic-path Studio preset index (see
    /// `shared::studio_preset_to_index`/`from_index`) - default `1`
    /// (`Natural`), matching the previous hardcoded default.
    #[serde(default = "default_studio_preset")]
    pub mic_studio_preset: u8,
    /// Noise reduction strength of the mic path: 0 Maximum, 1 Balanced, 2 Gentle (see `bvc_hush::STRENGTH_ATTEN_LIM_DB`).
    /// Maximum can cut soft speech; Gentle keeps it but leaves a little more noise in pauses. Default Balanced.
    #[serde(default = "default_nr_strength")]
    pub mic_nr_strength: u8,
    /// Mic boost before noise cleanup (for quiet mics such as Bluetooth earbuds in call mode): the on/off switch.
    /// Default off, so wired and USB mics keep their sound until the user turns it on.
    #[serde(default)]
    pub mic_boost_on: bool,
    /// The Mic boost slider in dB, `0..=dsp_core::MIC_BOOST_MAX_DB`; kept while the switch is off.
    #[serde(default = "default_mic_boost_db")]
    pub mic_boost_db: u8,
    /// Who uses this copy: shown in the sidebar and on the Profile page.
    #[serde(default)]
    pub user_name: String,
    #[serde(default)]
    pub user_email: String,
    /// The pasted license key (empty = none). Checked on every start with the public key built into the app.
    #[serde(default)]
    pub license_key: String,
    /// The licence key (or test code) the installer stored for this PC (`HKLM\...\Policies\ClearSpeak\LicenseKey`)
    /// that this person's settings already took, so a key removed later by signing out is not taken again.
    #[serde(default)]
    pub installer_key_taken: String,
    /// Unix seconds of the first launch. No longer used (there is no free trial in the app); kept so old settings files load.
    #[serde(default)]
    pub first_run_at: u64,
    /// The latest time this app has seen (unix seconds); a clock set far behind it is treated as wrong. See `clock_guard`.
    #[serde(default)]
    pub last_seen_at: u64,
    /// Layout version of this file (1 = current). Lets a later release migrate old files instead of guessing.
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    /// "AEC" - removed from the GUI/engine (AEC and the hardware-output
    /// loopback tap it depended on were the largest source of instability
    /// all session and the reference Linux project has no AEC either).
    /// Field kept (rather than deleted) purely so an old `settings.json`
    /// with this key still deserializes cleanly; nothing reads it any more.
    #[serde(default)]
    #[allow(dead_code)]
    aec_on: bool,
    /// Echo cancellation: removes the call audio your speakers play from what your mic hears. Default ON; it
    /// only acts while call audio is being played (see `crates/aec`).
    #[serde(default = "default_true")]
    pub echo_cancel_on: bool,
    /// "RNNoise (outbound, before Virtual Speaker forward)" - default ON.
    /// Replaces the old combined `speaker_cleanup_on` field: the outbound
    /// path is now 3 independently-toggleable stages, mirroring the mic
    /// side.
    #[serde(default = "default_true")]
    pub speaker_noise_on: bool,
    /// "BVC (outbound, after Noise)" - default ON (subject to its own
    /// independent `speaker_bvc_available` force-off, separate from
    /// `mic_bvc_on`'s `mic_bvc_available`).
    #[serde(default = "default_true")]
    pub speaker_bvc_on: bool,
    /// "Studio (outbound)" - default ON.
    #[serde(default = "default_true")]
    pub speaker_studio_on: bool,
    /// Speaker-path Studio preset index - independent of `mic_studio_preset`.
    #[serde(default = "default_studio_preset")]
    pub speaker_studio_preset: u8,
    /// Loud-sound (acoustic shock) protection on the call audio the agent hears (`dsp_core::ShockGuard`). Default ON,
    /// and profiles leave it alone: it is hearing protection, not a sound preference.
    #[serde(default = "default_true")]
    pub speaker_shock_guard_on: bool,
    /// Show today's listening exposure on the card and warn at 80% / 100% (`dsp_core::ExposureMeter`). The meter
    /// itself always runs; this only controls what is shown.
    #[serde(default = "default_true")]
    pub exposure_meter_on: bool,
    /// Headset loudness for the exposure estimate: dB SPL at the ear for a full-scale signal with the Windows volume
    /// at maximum. 100 suits most call-centre headsets.
    #[serde(default = "default_headset_db_spl")]
    pub headset_db_spl: u8,
    /// Low-end PC mode: pause the heaviest extras step by step while this PC cannot keep up (`perf_governor`).
    /// Default ON. Never changes the other switches.
    #[serde(default = "default_true")]
    pub perf_auto_on: bool,
    /// "Speaker Tap (inbound, read-only)" - removed along with AEC (see
    /// `aec_on`'s doc comment); kept only so an old `settings.json` still
    /// deserializes.
    #[serde(default)]
    #[allow(dead_code)]
    speaker_tap_on: bool,
    /// WASAPI render-device id the engine renders the processed mic signal
    /// into (the "virtual mic target", e.g. one VB-Cable instance's "CABLE
    /// Input"). `None` until auto-detected or chosen by the user.
    pub virtual_mic_target_id: Option<String>,
    /// WASAPI capture-device id the engine captures "other apps' speaker
    /// output" from (the "virtual speaker source", e.g. a *second*,
    /// independent virtual cable instance's capture endpoint). `None` until
    /// chosen by the user - see `docs/VIRTUAL_DEVICES.md`: this one in
    /// particular cannot be auto-selected safely in the common case where
    /// only one virtual cable product is installed.
    pub virtual_speaker_source_id: Option<String>,
    /// Call audio (cleaning what you hear from the caller) switched on. Default OFF: the whole speaker path
    /// (capture, processing, playback) stays stopped, whatever source is saved, so the microphone alone is enough.
    /// Picking a call-audio source turns it on; the saved source is kept while it is off.
    #[serde(default)]
    pub call_audio_on: bool,
    /// WASAPI capture-device id to use for the real physical microphone
    /// input, instead of the OS default recording device (e.g. a Bluetooth
    /// headset mic vs. a built-in mic). `None` means "use the system default
    /// capture device", matching `MicCapture::start_default`'s existing
    /// behavior. Like the two virtual-device ids above, changing this only
    /// takes effect on next launch, not live.
    #[serde(default)]
    pub physical_mic_device_id: Option<String>,
    /// Name of the chosen microphone ("Headset (Jabra Evolve2 65)"), shown in the picker while it is unplugged.
    #[serde(default)]
    pub physical_mic_name: Option<String>,
    /// Whether the "Monitor (hear processed mic locally)" diagnostic path is
    /// enabled - default OFF. When on (and `monitor_device_id` is set), the
    /// fully-processed mic signal (after Noise/BVC/Studio) is also
    /// rendered to a second, independent real output device, entirely
    /// separate from the virtual-mic-target pipeline, so the user can A/B
    /// test the effect of the DSP stages without needing VB-Cable installed
    /// at all.
    #[serde(default)]
    pub monitor_enabled: bool,
    /// Virtual microphone switched on: the cleaned voice goes to the virtual mic ("Send cleaned audio to" and the
    /// ClearSpeak Microphone driver). Off sends silence there, so meeting apps hear nothing. Default ON (older settings
    /// files without this field keep working as before).
    #[serde(default = "default_true")]
    pub virtual_mic_on: bool,
    /// WASAPI render-device id the monitor path renders into (e.g. the
    /// user's headphones). `None` means the monitor path is not started at
    /// all, regardless of `monitor_enabled`.
    #[serde(default)]
    pub monitor_device_id: Option<String>,
    /// WASAPI render-device id the speaker-outbound path renders the
    /// cleaned incoming-call audio into - the user's actual physical
    /// speakers/headphones. `None` means the system default output device.
    /// Distinct from `monitor_device_id` (a diagnostic A/B path for the MIC
    /// signal) - this is the real, continuously-running speaker-path output.
    #[serde(default)]
    pub real_speaker_output_device_id: Option<String>,
    /// Which BVC backend is selected for the speaker-outbound path -
    /// Off/Hush/DeepFilterNet only (see `tse_engine::SpeakerBvcBackend`).
    /// Deliberately NOT the same enum as `mic_bvc_backend`.
    /// `Hush (bpo_v1)` (see `tse_engine::BvcBackend::HushBpoV1`) is mic-path
    /// only for now - no speaker-path instance of this checkpoint exists
    /// yet (one could be added the same way the speaker path's own Hush
    /// instance already exists, if ever needed).
    #[serde(default = "default_speaker_bvc_backend")]
    pub speaker_bvc_backend: u8,
    /// Strength of the caller-side Hush (0 Maximum, 1 Balanced, 2 Gentle; see `bvc_hush::STRENGTH_ATTEN_LIM_DB`).
    /// Default Gentle (see `default_speaker_nr_strength`).
    #[serde(default = "default_speaker_nr_strength")]
    pub speaker_nr_strength: u8,
    /// Which BVC backend is selected for the mic path - Off/Hush/DeepFilterNet/
    /// Hush-bpo_v1 (see `tse_engine::BvcBackend`), encoded the same "plain
    /// `u8` index" way `mic_studio_preset` already is. Default `1` (Hush),
    /// matching this project's previous behavior (BVC was always Hush, just
    /// on/off) - an existing user's saved `mic_bvc_on` preference is still
    /// honored for whether Hush actually runs (see `EngineHandles`); this
    /// field only decides *which* backend an "on" BVC toggle means. Saved
    /// indices of the removed target-speaker/Vanta backends load as Hush
    /// (see `BvcBackend::from_index`).
    #[serde(default = "default_bvc_backend")]
    pub mic_bvc_backend: u8,
    /// Set once the user has explicitly clicked "Continue"/"Skip" past the
    /// first-run setup screen while a compatibility check was failing.
    /// Suppresses re-showing the setup screen for *that* reason on
    /// subsequent launches. Deliberately does **not** suppress it for a
    /// missing BVC model file - that check is always redone fresh at every
    /// launch (cheap) and the screen is shown again if the model is (still,
    /// or again) missing, so this flag can never hide a real, currently-true
    /// problem - only a compatibility warning the user has already seen and
    /// chosen to proceed past once.
    #[serde(default)]
    pub setup_acknowledged: bool,
    /// Accent conversion switch - its own toggle, independent of BVC. Default
    /// OFF; `#[serde(default)]` keeps every older `settings.json` loading.
    #[serde(default)]
    pub accent_on: bool,
    /// Which American voice Accent uses: an index into `accent_onnx::VOICE_NAMES` (1-3 male 1-3, 4-6 female 1-3,
    /// 7-8 male 4-5, 9-10 female 4-5); `0`/out of range = male 1. Use
    /// [`Settings::accent_voice_index`] rather than reading this directly.
    #[serde(default)]
    pub accent_voice: u8,
    /// Accent voice "Auto": the engine detects whether the agent is male or female and uses the voice of that gender
    /// with the same number as `accent_voice` (male 2 <-> female 2). A voice picked by hand turns it off. On for new
    /// installs; `#[serde(default)]` = off for an older `settings.json`, so an existing hand-picked voice stays.
    #[serde(default)]
    pub accent_voice_auto: bool,
    /// Accent "My voice": speak with the agent's own recorded voice (70% own, 30% the nearest American voice) instead
    /// of an American voice; needs a recording ("Record my voice"). Off by default and for older files.
    #[serde(default)]
    pub accent_own_voice: bool,
    /// Live transcript (speech-to-text of your own mic). Default OFF; `#[serde(default)]` keeps older files loading.
    #[serde(default)]
    pub transcript_on: bool,
    /// Saved transcripts older than this many days are deleted (0 = keep forever). Older files: 30.
    #[serde(default = "default_transcript_keep_days")]
    pub transcript_keep_days: u32,
    /// Automatic call recording: every call is recorded (stereo WAV, agent left / caller right) and transcribed to
    /// its own files, starting and stopping with the call (`call_session`). Default ON, also for older files.
    #[serde(default = "default_true")]
    pub record_calls: bool,
    /// After each recorded call, fill the CRM form from its transcript on this PC (`call_form`), for the agent to
    /// check and copy. Default ON, also for older files (it does nothing until the form model is installed).
    #[serde(default = "default_true")]
    pub call_form_on: bool,
    /// How a call's start and end are found (Call recording tab): 1 = the VICIdial agent screen in the browser (no
    /// password), 2 = the caller's voice (falls back to the microphone), 3 = the VICIdial API (needs an API user and
    /// password). See `call_session::METHOD_*`. Default 2.
    #[serde(default = "default_record_method")]
    pub record_method: u8,
    /// "CPU limit" (Advanced tab), in tenths of a core: 10 = 1 core (lightest), 15 = 1.5 (default), 20 = 2 cores,
    /// 0 = Auto. Sets how many threads the accent uses; the voice itself is the same at every limit. Applies at the
    /// next start of ClearSpeak.
    #[serde(default = "default_cpu_limit")]
    pub cpu_limit_tenths: u8,
    /// VICIdial (agents logged in all shift on one eyeBeam line): with these set, a recording starts when VICIdial
    /// puts a customer through to this agent and stops when that customer is gone, named with the customer's
    /// number. Empty URL = not used. Example URL: `http://dialer.local/vicidial/non_agent_api.php`.
    #[serde(default)]
    pub vicidial_url: String,
    /// The API user (Non-Agent API access) and its password, stored encrypted (`dpapi::protect`).
    #[serde(default)]
    pub vicidial_api_user: String,
    #[serde(default)]
    pub vicidial_api_pass: String,
    /// This agent's VICIdial user ID.
    #[serde(default)]
    pub vicidial_agent_user: String,
    /// Built-in phone (Phone tab): the SIP account. Its password is not in here but in `phone_password`, encrypted
    /// (`dpapi::protect`).
    #[serde(default)]
    pub phone_account: sip_phone::Account,
    #[serde(default)]
    pub phone_password: String,
    /// Sign the phone in when ClearSpeak starts (set by a successful Sign in, cleared by Sign out).
    #[serde(default)]
    pub phone_auto_sign_in: bool,
    /// Accent conversion switches on while a phone call is connected and back off afterwards. Default ON.
    #[serde(default = "default_true")]
    pub phone_accent_on_calls: bool,
    /// The phone's contacts (older files kept them as [name, number] pairs; they load into "My team").
    #[serde(default)]
    pub phone_contacts: Vec<PhoneContact>,
    /// The small window shows the phone (dial pad) instead of the voice controls. Off for older files.
    #[serde(default)]
    pub phone_view: bool,
    /// A pop-up comes up by the tray when a call rings (also with the window closed). Default ON.
    #[serde(default = "default_true")]
    pub phone_popup: bool,
    /// The phone's "Calls & contacts" panel is open beside it.
    #[serde(default)]
    pub phone_panel: bool,
    /// Compact ("collapsed") window: a small always-on-top bar with the main switches. Default OFF (full window);
    /// `#[serde(default)]` keeps older files loading.
    #[serde(default)]
    pub compact_mode: bool,
    /// Dark window theme. Default OFF (light); `#[serde(default)]` keeps older files loading.
    #[serde(default)]
    pub theme_dark: bool,
    /// Launch ClearSpeak at Windows sign-in (HKCU Run key, see `sysutil::set_autostart`). Default OFF.
    #[serde(default)]
    pub start_with_windows: bool,
    /// Closing the window hides it to a notification-area icon instead of quitting (see `tray.rs`). Default OFF.
    #[serde(default)]
    pub minimize_to_tray: bool,
    /// Last profile picked in the header (see `ui_logic::PROFILES`); empty = none. Only shown while the switches
    /// still match it.
    #[serde(default)]
    pub profile: String,
}

impl Settings {
    /// The voice index to use when Accent is on (always `1..=VOICE_NAMES.len()`).
    pub fn accent_voice_index(&self) -> u8 {
        if (1..=accent_onnx::VOICE_NAMES.len() as u8).contains(&self.accent_voice) { self.accent_voice } else { 1 }
    }
    /// The value for `AccentHandle::set_voice`: `0` (off) unless the toggle is on.
    pub fn accent_effective_voice(&self) -> u8 {
        if self.accent_on { self.accent_voice_index() } else { 0 }
    }
}

fn default_transcript_keep_days() -> u32 {
    crate::transcript_files::DEFAULT_KEEP_DAYS
}

fn default_record_method() -> u8 {
    crate::call_session::METHOD_VOICE
}

pub const CPU_LIMITS: [u8; 4] = [10, 15, 20, 0];

fn default_cpu_limit() -> u8 {
    15
}

/// "1 core", "1.5 cores", "2 cores", "Auto".
pub fn cpu_limit_label(tenths: u8) -> String {
    match tenths {
        0 => "Auto".to_string(),
        10 => "1 core".to_string(),
        t if t % 10 == 0 => format!("{} cores", t / 10),
        t => format!("{}.{} cores", t / 10, t % 10),
    }
}

fn default_true() -> bool {
    true
}

fn default_schema_version() -> u32 {
    1
}

fn default_nr_strength() -> u8 {
    1
}

fn default_mic_boost_db() -> u8 {
    dsp_core::MIC_BOOST_DEFAULT_DB
}

fn default_headset_db_spl() -> u8 {
    dsp_core::DEFAULT_HEADSET_DB_SPL as u8
}

fn default_studio_preset() -> u8 {
    1 // Natural
}

fn default_bvc_backend() -> u8 {
    tse_engine::BvcBackend::Hush.to_index()
}

/// Off: on real calls (Phase 0, docs/SPEAKER_CLEANUP.md) Hush cut the customer's voice by 5-8 dB while removing only
/// 2.5-3.4 dB of their background, so caller cleanup is RNNoise alone unless a BVC model is picked by hand.
fn default_speaker_bvc_backend() -> u8 {
    tse_engine::SpeakerBvcBackend::Off.to_index()
}

/// Gentle: phone audio is quiet and narrowband, and stronger settings cut the customer's soft words.
fn default_speaker_nr_strength() -> u8 {
    2
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mic_noise_on: true,
            mic_voice_gate_on: false,
            mic_bvc_on: true,
            mic_studio_on: true,
            mic_studio_preset: default_studio_preset(),
            mic_nr_strength: default_nr_strength(),
            mic_boost_on: false,
            mic_boost_db: default_mic_boost_db(),
            user_name: String::new(),
            user_email: String::new(),
            license_key: String::new(),
            installer_key_taken: String::new(),
            first_run_at: 0,
            last_seen_at: 0,
            schema_version: default_schema_version(),
            aec_on: false,
            echo_cancel_on: true,
            // A new install starts on the Default profile: the call path is off, switch by switch.
            speaker_noise_on: false,
            speaker_bvc_on: false,
            speaker_studio_on: false,
            speaker_studio_preset: default_studio_preset(),
            speaker_shock_guard_on: true,
            exposure_meter_on: true,
            headset_db_spl: default_headset_db_spl(),
            perf_auto_on: true,
            speaker_tap_on: true,
            virtual_mic_target_id: None,
            virtual_speaker_source_id: None,
            call_audio_on: false,
            physical_mic_device_id: None,
            physical_mic_name: None,
            monitor_enabled: false,
            virtual_mic_on: true,
            monitor_device_id: None,
            real_speaker_output_device_id: None,
            speaker_bvc_backend: default_speaker_bvc_backend(),
            speaker_nr_strength: default_speaker_nr_strength(),
            mic_bvc_backend: default_bvc_backend(),
            setup_acknowledged: false,
            accent_on: false,
            accent_voice: 1,
            accent_voice_auto: true,
            accent_own_voice: false,
            transcript_on: false,
            transcript_keep_days: crate::transcript_files::DEFAULT_KEEP_DAYS,
            record_calls: true,
            call_form_on: true,
            record_method: crate::call_session::METHOD_VOICE,
            cpu_limit_tenths: default_cpu_limit(),
            vicidial_url: String::new(),
            vicidial_api_user: String::new(),
            vicidial_api_pass: String::new(),
            vicidial_agent_user: String::new(),
            phone_account: sip_phone::Account::default(),
            phone_password: String::new(),
            phone_auto_sign_in: false,
            phone_accent_on_calls: true,
            phone_contacts: Vec::new(),
            phone_view: false,
            phone_popup: true,
            phone_panel: false,
            compact_mode: false,
            theme_dark: false,
            start_with_windows: false,
            minimize_to_tray: false,
            profile: "Default".to_string(),
        }
    }
}

/// `%LOCALAPPDATA%\ClearSpeak\settings.json`, read directly from the
/// `LOCALAPPDATA` environment variable. Deliberately not using the `dirs`
/// crate: one env var read is simpler than an extra dependency for
/// something this small, and avoids pinning yet another crate version.
pub fn settings_path() -> Option<PathBuf> {
    // Through `app_data_dir`, so the folder from before the rename is moved first.
    std::env::var_os("LOCALAPPDATA")?;
    Some(crate::setup::app_data_dir().join("settings.json"))
}

/// Loads settings from disk, falling back to `Settings::default()` if the
/// file doesn't exist, can't be read, or contains invalid JSON. Never
/// panics or propagates an error - a missing/corrupt settings file is not
/// fatal to starting the app.
///
/// A first launch (file doesn't exist yet) is silent - that's the expected,
/// ordinary case, not a problem. A file that exists but fails to parse is
/// logged: from the user's point of view this looks exactly like "all my
/// settings got reset for no reason", and without a log line there would be
/// no way to tell that apart from, say, a UI bug that never persisted the
/// setting in the first place.
pub fn load() -> Settings {
    let mut s = load_file();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if take_installer_key(&mut s, crate::server_link::agent::policy_value("LicenseKey"), now) {
        match save(&s) {
            Ok(()) => crate::log_info!("[license] licence key from setup taken for this person"),
            Err(e) => crate::log_error!("[license] could not save the licence key from setup: {e}"),
        }
    }
    if !crate::ui_logic::VOICE_AUTO_OFFERED {
        s.accent_voice_auto = false;
    }
    if !crate::ui_logic::VOICE_CHOICE_OFFERED {
        s.accent_own_voice = false;
    }
    s
}

/// The setup screen "Licence key" stores the key (or the test code) machine-wide; each person's settings take it the
/// first time they find it, if they have no license yet. Returns true when it was taken (the caller saves).
pub fn take_installer_key(s: &mut Settings, machine: Option<String>, now: u64) -> bool {
    let Some(key) = machine else { return false };
    if s.installer_key_taken == key || !s.license_key.trim().is_empty() {
        return false;
    }
    let token = if key == crate::dev_code::CODE {
        if !crate::dev_code::ENABLED {
            return false;
        }
        s.user_name = "Developer (test build)".to_string();
        s.user_email.clear();
        crate::dev_code::token("", now)
    } else {
        if let Ok((_, p)) = license::token::signing_key(&key, &crate::license_key::PUBLIC_KEY) {
            s.user_name = p.name.clone();
            s.user_email = p.email.clone();
        }
        key.clone()
    };
    s.license_key = crate::dpapi::protect(&token);
    s.installer_key_taken = key;
    true
}

fn load_file() -> Settings {
    let Some(path) = settings_path() else {
        return Settings::default();
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
            crate::log_error!(
                "[clearspeakrt] settings file at {} is corrupt/unreadable ({e}); \
                 falling back to defaults (your previous selections were not preserved)",
                path.display()
            );
            Settings::default()
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::default(),
        Err(e) => {
            crate::log_error!(
                "[clearspeakrt] failed to read settings file at {} ({e}); falling back to defaults",
                path.display()
            );
            Settings::default()
        }
    }
}

/// Persists settings to disk, creating `%LOCALAPPDATA%\ClearSpeak\` if needed.
/// Returns an error (not a panic) if `LOCALAPPDATA` isn't set or the write
/// fails; callers treat persistence failure as non-fatal (log and continue).
pub fn save(settings: &Settings) -> anyhow::Result<()> {
    let Some(path) = settings_path() else {
        anyhow::bail!("LOCALAPPDATA is not set; cannot persist settings");
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(settings)?;
    // Write a temp file and rename it over the real one, so a crash mid-write never leaves half a settings file.
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_and_new_contacts_load() {
        let v: Vec<PhoneContact> = serde_json::from_str(r#"[["Front desk","2001"],{"name":"Queue 1","number":"3001","group":"Queues"}]"#).unwrap();
        assert_eq!(v[0], PhoneContact { name: "Front desk".into(), number: "2001".into(), group: "My team".into() });
        assert_eq!(v[1].group, "Queues");
        let back: Vec<PhoneContact> = serde_json::from_str(&serde_json::to_string(&v).unwrap()).unwrap();
        assert_eq!(back, v);
    }

    #[test]
    fn defaults_match_spec() {
        let s = Settings::default();
        assert!(s.mic_noise_on, "RNNoise defaults ON");
        assert!(s.mic_bvc_on, "BVC preference defaults ON (actual availability is gated separately)");
        assert!(s.mic_studio_on, "Studio defaults ON");
        assert!(!s.speaker_noise_on && !s.speaker_bvc_on && !s.speaker_studio_on, "a new install starts with the call path off");
        assert_eq!(s.profile, "Default");
        assert_eq!(s.mic_studio_preset, 1, "mic Studio preset defaults to Natural");
        assert_eq!(s.speaker_studio_preset, 1, "speaker Studio preset defaults to Natural");
        assert!(s.virtual_mic_target_id.is_none());
        assert!(s.virtual_speaker_source_id.is_none(), "call audio stays off until a source is chosen");
        assert!(!s.call_audio_on, "call audio defaults OFF");
        assert!(!s.start_with_windows, "start with computer defaults OFF");
        assert!(s.physical_mic_device_id.is_none(), "physical mic device defaults to auto/default");
        assert!(!s.monitor_enabled, "monitor path defaults OFF");
        assert!(s.monitor_device_id.is_none());
        assert_eq!(
            s.mic_bvc_backend,
            tse_engine::BvcBackend::Hush.to_index(),
            "BVC backend defaults to Hush, matching this project's previous (pre-TSE) behavior"
        );
        assert!(s.real_speaker_output_device_id.is_none(), "real speaker output defaults to auto/default");
        assert_eq!(
            s.speaker_bvc_backend,
            tse_engine::SpeakerBvcBackend::Off.to_index(),
            "caller BVC defaults to Off: on real calls Hush cut the customer's voice more than their background"
        );
        assert_eq!(s.speaker_nr_strength, 2, "caller strength defaults to Gentle");
        assert!(!s.setup_acknowledged, "setup screen must not be pre-acknowledged by default");
    }

    #[test]
    fn settings_json_from_before_tse_fields_existed_still_loads() {
        // Simulates a real settings.json written before this task added
        // `mic_bvc_backend` - must still deserialize via `#[serde(default)]`,
        // falling back to Hush rather than losing every other saved preference.
        let json = r#"{
            "mic_noise_on": true,
            "mic_bvc_on": true,
            "mic_studio_on": true,
            "aec_on": false,
            "speaker_tap_on": true,
            "virtual_mic_target_id": null,
            "virtual_speaker_source_id": null
        }"#;
        let s: Settings = serde_json::from_str(json).expect("old-format settings.json must still parse");
        assert_eq!(s.mic_bvc_backend, tse_engine::BvcBackend::Hush.to_index());
    }

    #[test]
    fn settings_json_with_removed_enrollment_fields_still_loads() {
        let json = r#"{
            "mic_noise_on": true,
            "mic_bvc_on": true,
            "mic_studio_on": true,
            "aec_on": false,
            "speaker_tap_on": true,
            "virtual_mic_target_id": null,
            "virtual_speaker_source_id": null,
            "reference_sentence": "old sentence",
            "recording_playback_device_id": "{dev}",
            "mic_bvc_backend": 4
        }"#;
        let s: Settings = serde_json::from_str(json).expect("settings with removed keys must still parse");
        assert_eq!(tse_engine::BvcBackend::from_index(s.mic_bvc_backend), tse_engine::BvcBackend::Hush);
    }

    #[test]
    fn round_trips_bvc_backend_through_json() {
        let mut s = Settings::default();
        s.mic_bvc_backend = tse_engine::BvcBackend::DeepFilter.to_index();
        let json = serde_json::to_string(&s).expect("serialize");
        let back: Settings = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(s, back);
    }

    #[test]
    fn settings_json_from_before_speaker_bvc_fields_existed_still_loads() {
        // Simulates a real settings.json written before this task added
        // `real_speaker_output_device_id`/`speaker_bvc_backend` - must still
        // deserialize via `#[serde(default)]`.
        let json = r#"{
            "mic_noise_on": true,
            "mic_bvc_on": true,
            "mic_studio_on": true,
            "aec_on": false,
            "speaker_tap_on": true,
            "virtual_mic_target_id": null,
            "virtual_speaker_source_id": null
        }"#;
        let s: Settings = serde_json::from_str(json).expect("old-format settings.json must still parse");
        assert!(s.real_speaker_output_device_id.is_none());
        // A settings file from before the field existed gets today's default: caller BVC off (RNNoise only).
        assert_eq!(s.speaker_bvc_backend, tse_engine::SpeakerBvcBackend::Off.to_index());
        assert_eq!(s.speaker_nr_strength, 2, "caller strength defaults to Gentle");
    }

    #[test]
    fn round_trips_real_speaker_output_and_speaker_bvc_backend_through_json() {
        let mut s = Settings::default();
        s.real_speaker_output_device_id = Some("{some-device-id}".to_string());
        s.speaker_bvc_backend = tse_engine::SpeakerBvcBackend::DeepFilter.to_index();
        let json = serde_json::to_string(&s).expect("serialize");
        let back: Settings = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(s, back);
    }

    #[test]
    fn settings_json_from_before_physical_mic_and_monitor_fields_existed_still_loads() {
        // Simulates a real settings.json written before this task added
        // `physical_mic_device_id`/`monitor_enabled`/`monitor_device_id` -
        // must still deserialize via `#[serde(default)]`.
        let json = r#"{
            "mic_noise_on": true,
            "mic_bvc_on": true,
            "mic_studio_on": true,
            "aec_on": false,
            "speaker_tap_on": true,
            "virtual_mic_target_id": null,
            "virtual_speaker_source_id": null
        }"#;
        let s: Settings = serde_json::from_str(json).expect("old-format settings.json must still parse");
        assert!(s.physical_mic_device_id.is_none());
        assert!(!s.monitor_enabled);
        assert!(s.monitor_device_id.is_none());
    }

    #[test]
    fn round_trips_physical_mic_and_monitor_fields_through_json() {
        let mut s = Settings::default();
        s.physical_mic_device_id = Some("{aaaa-bbbb}".into());
        s.monitor_enabled = true;
        s.monitor_device_id = Some("{cccc-dddd}".into());
        let json = serde_json::to_string(&s).expect("serialize");
        let back: Settings = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(s, back);
    }

    #[test]
    fn settings_json_from_before_setup_acknowledged_existed_still_loads() {
        // Simulates a real settings.json written by an older build that
        // predates this field: it must still deserialize (via `#[serde(default)]`)
        // rather than losing every other saved preference just because one
        // new field is missing.
        let json = r#"{
            "mic_noise_on": true,
            "mic_bvc_on": false,
            "mic_studio_on": true,
            "aec_on": true,
            "speaker_cleanup_on": true,
            "speaker_tap_on": false,
            "virtual_mic_target_id": null,
            "virtual_speaker_source_id": null
        }"#;
        let s: Settings = serde_json::from_str(json).expect("old-format settings.json must still parse");
        assert!(!s.setup_acknowledged);
        assert!(!s.mic_bvc_on);
        assert!(s.aec_on);
        // Fields added after this format, including the replacement for the
        // old single `speaker_cleanup_on`, must fall back to their defaults.
        assert!(s.speaker_noise_on);
        assert!(s.speaker_bvc_on);
        assert!(s.speaker_studio_on);
        assert_eq!(s.mic_studio_preset, 1);
        assert_eq!(s.speaker_studio_preset, 1);
    }

    #[test]
    fn settings_json_with_old_combined_speaker_cleanup_field_still_loads() {
        // A real settings.json written before Task 3 split the combined
        // toggle into 3 - the now-unknown `speaker_cleanup_on` key must be
        // ignored (serde ignores unknown fields by default) rather than
        // failing deserialization, and the 3 new fields fall back to their
        // defaults.
        let json = r#"{
            "mic_noise_on": true,
            "mic_bvc_on": true,
            "mic_studio_on": true,
            "aec_on": false,
            "speaker_cleanup_on": false,
            "speaker_tap_on": true,
            "virtual_mic_target_id": null,
            "virtual_speaker_source_id": null
        }"#;
        let s: Settings = serde_json::from_str(json).expect("must still parse despite the removed field");
        assert!(s.speaker_noise_on);
        assert!(s.speaker_bvc_on);
        assert!(s.speaker_studio_on);
    }

    #[test]
    fn settings_json_from_before_accent_existed_still_loads_with_accent_off() {
        let json = r#"{
            "mic_noise_on": true,
            "mic_bvc_on": true,
            "mic_studio_on": true,
            "aec_on": false,
            "speaker_tap_on": true,
            "virtual_mic_target_id": null,
            "virtual_speaker_source_id": null
        }"#;
        let s: Settings = serde_json::from_str(json).expect("old-format settings.json must still parse");
        assert!(!s.accent_on, "Accent defaults Off");
        assert!(s.echo_cancel_on, "Echo removal defaults On");
        assert_eq!(s.accent_effective_voice(), 0);
        assert_eq!(s.accent_voice_index(), 1, "a missing voice means American male 1");
        assert!(!Settings::default().accent_on);
    }

    #[test]
    fn round_trips_accent_voice_through_json() {
        let mut s = Settings::default();
        s.accent_on = true;
        s.accent_voice = 5;
        assert_eq!(s.accent_effective_voice(), 5);
        let json = serde_json::to_string(&s).expect("serialize");
        assert!(json.contains("\"accent_voice\":5") && json.contains("\"accent_on\":true"));
        let back: Settings = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(s, back);
    }

    #[test]
    fn round_trips_through_json() {
        let mut s = Settings::default();
        s.aec_on = true;
        s.mic_bvc_on = false;
        s.virtual_mic_target_id = Some("{11111111-2222-3333-4444-555555555555}".into());
        let json = serde_json::to_string(&s).expect("serialize");
        let back: Settings = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(s, back);
    }

    #[test]
    fn corrupt_json_falls_back_to_default_not_panic() {
        let back: Settings = serde_json::from_str("not valid json { [").unwrap_or_default();
        assert_eq!(back, Settings::default());
    }

    #[test]
    fn empty_json_object_fails_to_deserialize_and_falls_back() {
        // No fields are `Option`-defaulted by serde here (only `Option<String>`
        // fields tolerate missing keys as `None`; the bools are required), so
        // a bare `{}` must fail deserialization and callers must fall back
        // to `Settings::default()` rather than get a half-initialized value.
        let result: Result<Settings, _> = serde_json::from_str("{}");
        assert!(result.is_err());
    }
}

#[cfg(test)]
mod installer_key_tests {
    use super::*;

    #[test]
    fn the_setup_key_is_taken_once_and_never_over_a_license() {
        let mut s = Settings::default();
        assert!(!take_installer_key(&mut s, None, 1_000), "no key from setup: nothing");
        assert!(take_installer_key(&mut s, Some("CLNAI1.not.real".into()), 1_000));
        assert_eq!(crate::dpapi::unprotect(&s.license_key), "CLNAI1.not.real");
        assert_eq!(s.installer_key_taken, "CLNAI1.not.real");
        assert!(!take_installer_key(&mut s, Some("CLNAI1.not.real".into()), 2_000), "taken already");

        // Signed out later (key cleared): the same setup key is not forced back.
        s.license_key.clear();
        assert!(!take_installer_key(&mut s, Some("CLNAI1.not.real".into()), 3_000));

        // A license pasted by hand is never replaced by a different setup key.
        s.license_key = crate::dpapi::protect("CLNAI1.pasted");
        assert!(!take_installer_key(&mut s, Some("CLNAI1.other".into()), 4_000));
    }

    #[test]
    fn the_test_code_from_setup_becomes_a_dev_sign_in() {
        let mut s = Settings::default();
        let took = take_installer_key(&mut s, Some(crate::dev_code::CODE.into()), 5_000);
        assert_eq!(took, crate::dev_code::ENABLED);
        if took {
            assert_eq!(crate::dpapi::unprotect(&s.license_key), crate::dev_code::token("", 5_000));
            assert_eq!(s.user_name, "Developer (test build)");
        }
    }
}
