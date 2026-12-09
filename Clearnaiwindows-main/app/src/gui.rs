//! The single native window: mic-path and speaker-path stage togglers (each
//! path independently gating RNNoise/BVC/Studio, plus a live Studio preset
//! picker per path), a live realtime-status/
//! level indicator, and two device pickers for the virtual-cable roles
//! documented in `docs/VIRTUAL_DEVICES.md`.
//!
//! Built against `iced` 0.14's `iced::application(boot, update, view)`
//! builder API (confirmed current on docs.rs/crates.io on 2026-09-11 - see
//! the top-level report for the exact pages read; the older `Application`/
//! `Sandbox` trait API from pre-0.13 iced does not exist in this version).
//!
//! This module is portable: it only depends on `dsp_core` (for
//! `RealtimeStatus`/percentiles) and `crate::shared`/`crate::settings`
//! (also portable), never on `audio_io` or `engine` directly. `main.rs`
//! constructs the real (Windows) or inert (elsewhere) engine handles and
//! hands them in, so this file - and therefore the whole GUI layer - type
//! checks and its logic can in principle run on any platform `iced`
//! supports, even though the audio behind it is Windows-only.

use crate::setup::CompatibilityReport;
use crate::settings::Settings;
use crate::shared::{
    studio_preset_to_index, DeviceList, DeviceOption,
    EngineHandles, STUDIO_PRESET_NAMES,
};
use dsp_core::{classify_status, compute_percentiles, RealtimeStatus};
use tse_engine::BvcBackend;
use crate::ui_logic::Tab;
use iced::widget::{button, column, row, scrollable, text};
use iced::{Color, Element, Subscription};
use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

mod icons;
mod phone;
mod softphone;
mod style;
mod tabs;

/// Frame deadline in nanoseconds (10ms @ 48kHz), matching `dsp_core`'s frame
/// config - duplicated here (rather than importing a private constant) since
/// `dsp_core` only exposes `FRAME_SAMPLES`/`SAMPLE_RATE_HZ`, not a
/// precomputed deadline.
const DEADLINE_NS: u64 = (dsp_core::FRAME_SAMPLES as u64 * 1_000_000_000) / dsp_core::SAMPLE_RATE_HZ as u64;

/// Everything `gui::run` needs to boot the window, gathered in `main.rs`.
/// The audio engine (Windows) / inert stub (elsewhere) is always started up
/// front exactly as before `setup.rs` existed - a first-run setup screen
/// bolted in front of it never changes `engine.rs`'s bootstrap timing, it
/// only changes which screen is shown first.
pub struct Initial {
    /// Opened from the tray as the quick panel: place it at the bottom-right of the screen on the first tick.
    pub panel_at_start: bool,
    /// Start as the vertical card (clicking the program) instead of the horizontal bar (tray click).
    pub start_card: bool,
    /// The full window was asked for (tray "Open full window"): show the card with the password box open.
    pub ask_password: bool,
    /// Started by the engine for an incoming call: the small pop-up at the bottom-right.
    pub start_popup: bool,
    pub settings: Settings,
    pub handles: EngineHandles,
    pub devices: DeviceList,
    /// Extra non-fatal warnings gathered by `main.rs` itself (e.g. "not
    /// running on Windows"), shown alongside any the engine collected.
    pub extra_warnings: Vec<String>,
    /// Kept alive only so the real engine's OS threads (mic capture,
    /// render, loopback tap) live exactly as long as this window does - the
    /// GUI never inspects it. `None` on a platform with no real engine.
    pub keepalive: Option<Box<dyn std::any::Any + Send>>,
    /// Fresh (fast, synchronous) system compatibility check, run in
    /// `main.rs` before the window is created.
    pub compat: CompatibilityReport,
    /// `Some(message)` if `main.rs::bootstrap` failed to self-extract the
    /// embedded BVC DLL/model into `%LOCALAPPDATA%` (disk full, permission
    /// denied, etc.) - `None` means extraction succeeded (or was already
    /// up to date), i.e. the ordinary, expected case that needs no mention
    /// on the setup screen at all.
    pub bvc_extraction_error: Option<String>,
}

struct MainState {
    settings: Settings,
    handles: EngineHandles,
    devices: DeviceList,
    warnings: Vec<String>,
    status: RealtimeStatus,
    /// Post-chain peak ("After") and raw mic peak ("Before"), refreshed every Tick.
    level: f32,
    input_level: f32,
    _keepalive: Option<Box<dyn std::any::Any + Send>>,
    device_switch_seqs: Arc<DeviceSwitchSequences>,
    /// Live drop/underrun telemetry, refreshed every `Message::Tick` from
    /// `handles.counters` (plain atomic loads - see
    /// `dsp_core::FrameCounters`). Snapshotted into plain `u64`s here rather
    /// than read directly in `view_main` so the view function stays a pure
    /// function of `MainState`, matching this module's existing pattern for
    /// `status`/`level`.
    io_counters_snapshot: IoCountersSnapshot,
    /// Same idea as `status`/`io_counters_snapshot` above, but for the
    /// speaker-outbound pipeline - its own, independent telemetry (see
    /// `EngineHandles::speaker_counters`/`speaker_latency_log`), so the two
    /// directions can be told apart instead of one merged status.
    speaker_status: RealtimeStatus,
    speaker_io_counters_snapshot: IoCountersSnapshot,
    /// How many *consecutive* ticks `status` has read `Overloaded` - reset
    /// to 0 the instant it isn't. A single blip (one slow frame under a
    /// momentary system hiccup) is normal and not worth interrupting the
    /// user about; `LOW_CPU_SUGGESTION_THRESHOLD_TICKS` consecutive ticks
    /// (a few real seconds, at the ~250ms tick rate `Subscription`/`main.rs`
    /// drives) means the overload is sustained, not transient.
    consecutive_overloaded_ticks: u32,
    /// Once true, stays true for the rest of the session (until the user
    /// actually clicks Low CPU mode) rather than flickering on/off as
    /// `status` bounces around Overloaded's boundary - a suggestion that
    /// appears and disappears every couple of seconds would be more
    /// annoying than useful.
    show_low_cpu_suggestion: bool,
    /// Selected tab of the full window. Not persisted (always opens on Home).
    tab: Tab,
    /// The Phone page (softphone screen).
    phone: phone::PhoneUi,
    /// Transcript tab: the search box text and the result line of the last Export / Open folder / Copy.
    transcript_query: String,
    transcript_note: Option<String>,
    /// Call recording tab: the VICIdial API password being typed (saved encrypted on "Save password", never kept in
    /// the settings as plain text) and the result line of that.
    vici_pass_input: String,
    vici_note: Option<String>,
    /// Advanced tab: result line of Export logs / Start with Windows / Reset, and whether the next Reset click
    /// is the confirming one (cleared when the tab changes).
    diag_note: Option<String>,
    reset_armed: bool,
    /// When "Delete all" transcripts was pressed once; a second press within 10 s deletes.
    delete_transcripts_armed: Option<std::time::Instant>,
    /// When Sign out was clicked once; a second click within 10 s signs out.
    sign_out_armed: Option<std::time::Instant>,
    /// Call recording tab: the newest recordings (re-read every few seconds while the tab is open), when they were
    /// read, and the result line of Play / Show in folder.
    recent_recordings: Vec<crate::transcript_files::RecentRecording>,
    recordings_read_at: Option<std::time::Instant>,
    recording_note: Option<String>,
    /// Call recording tab: the CRM form of one call, open for checking and correcting (`call_form`), and the
    /// result line of Save / Copy.
    call_form: Option<crate::call_form::Shown>,
    call_form_note: Option<String>,
    /// During a recorded call: what the patterns have heard so far (phone, email, ZIP, state), shown live.
    live_form: Option<LiveForm>,
    /// Call form tab: the questions being edited (None: not editing) and the result line of Save.
    form_draft: Option<Vec<DraftQ>>,
    form_note: Option<String>,
    cpu_percent: Option<f32>,
    /// Problems to show as a banner (every tab and the collapsed bar); `logged_alerts` remembers which keys were
    /// already written to the log so each problem is logged once when it appears and once when it clears.
    alerts: Vec<crate::ui_logic::Alert>,
    logged_alerts: Vec<&'static str>,
    /// Admin Server: the last message the agent dismissed, and the engine's sign-out count already acted on (`None`
    /// until first seen).
    admin_dismissed: u32,
    server_sign_out_seen: Option<u32>,
    /// Opened from the tray as the quick panel: move it to the bottom-right of the screen on the first tick.
    place_panel: bool,
    /// A full window was just opened: shrink it to the screen if the default is too big.
    fit_full: bool,
    /// Whether the window currently has its title bar (the collapsed bar has none).
    decorated: bool,
    /// Which small shape the window has while `settings.compact_mode`: the vertical card (true) or the horizontal bar.
    card: bool,
    /// The full window opens only after the settings password was entered in this window; collapsing locks it again.
    unlocked: bool,
    /// The password box, shown in place of the quick panel's controls while `Some`.
    password: Option<PasswordPrompt>,
    /// The tab to open once the password is accepted.
    pending_tab: Tab,
    /// Wrong settings passwords in a row, and the end of the one-minute wait after three.
    pw_fails: u8,
    pw_wait_until: Option<std::time::Instant>,
    /// The last click or key in this window: the admin settings lock again after 5 minutes without one.
    last_input: std::time::Instant,
    /// The license key being typed on the Profile page, and the result of the last Apply.
    license_input: String,
    /// Activation code typed on the Profile / sign-in page, and whether it is being sent.
    activation_input: String,
    activating: bool,
    license_note: Option<String>,
    /// The decrypted stored token and what it currently means; refreshed on Tick.
    license_token: String,
    license_status: license::Status,
    /// The PC's clock is far behind the latest time seen (see `clock_guard`): the license is not honoured meanwhile.
    clock_wrong: bool,
    /// How many Ticks in a row the accent has been paused (the banner waits for a lasting pause, not a blip).
    accent_paused_ticks: u32,
    /// "Test my voice": shown in place of the card's controls while `open`; also a section of the Microphone page.
    voice_test: VoiceTestUi,
    /// "Record my voice": the same recorder in My voice mode (record, preview, then "Use this voice").
    pub my_voice: VoiceTestUi,
}

/// What the window knows about the current voice test (the helper process does the work, see `voice_test`).
#[derive(Default)]
pub struct VoiceTestUi {
    /// Pre-shift check or My voice.
    pub mode: crate::voice_test::Mode,
    pub open: bool,
    /// The helper is recording or preparing the versions.
    pub running: bool,
    pub progress: crate::voice_test::Progress,
    pub results: Option<crate::voice_test::Results>,
    pub error: Option<String>,
    /// The version playing now and when it started (playback has no end event, so it is timed).
    pub playing: Option<(String, std::time::Instant)>,
    /// Ticks without a progress file while running (the helper did not start).
    stalled_ticks: u32,
}

#[derive(Default)]
struct PasswordPrompt {
    input: String,
    wrong: bool,
}

/// Id of the password box, so it can take the keyboard focus the moment it appears.
const PASSWORD_FIELD_ID: &str = "settings-password";

impl MainState {
    fn new(
        settings: Settings,
        handles: EngineHandles,
        devices: DeviceList,
        warnings: Vec<String>,
        keepalive: Option<Box<dyn std::any::Any + Send>>,
    ) -> Self {
        let license_token = crate::dpapi::unprotect(&settings.license_key);
        let phone = phone::PhoneUi::from_settings(&settings);
        Self {
            settings,
            handles,
            devices,
            warnings,
            status: RealtimeStatus::Bypass,
            level: 0.0,
            input_level: 0.0,
            _keepalive: keepalive,
            device_switch_seqs: Arc::new(DeviceSwitchSequences::default()),
            io_counters_snapshot: IoCountersSnapshot::default(),
            speaker_status: RealtimeStatus::Bypass,
            speaker_io_counters_snapshot: IoCountersSnapshot::default(),
            consecutive_overloaded_ticks: 0,
            show_low_cpu_suggestion: false,
            tab: Tab::Home,
            phone,
            transcript_query: String::new(),
            transcript_note: None,
            vici_pass_input: String::new(),
            vici_note: None,
            diag_note: None,
            reset_armed: false,
            delete_transcripts_armed: None,
            sign_out_armed: None,
            recent_recordings: Vec::new(),
            recordings_read_at: None,
            recording_note: None,
            call_form: None,
            call_form_note: None,
            live_form: None,
            form_draft: None,
            form_note: None,
            cpu_percent: None,
            alerts: Vec::new(),
            logged_alerts: Vec::new(),
            admin_dismissed: 0,
            server_sign_out_seen: None,
            place_panel: false,
            fit_full: false,
            decorated: true,
            card: false,
            unlocked: false,
            password: None,
            pending_tab: Tab::Home,
            pw_fails: 0,
            pw_wait_until: None,
            last_input: std::time::Instant::now(),
            accent_paused_ticks: 0,
            license_input: String::new(),
            activation_input: String::new(),
            activating: false,
            license_note: None,
            license_token,
            license_status: license::Status::SignIn,
            clock_wrong: false,
            voice_test: VoiceTestUi::default(),
            my_voice: VoiceTestUi { mode: crate::voice_test::Mode::MyVoice, ..Default::default() },
        }
    }
}

/// See `MainState::consecutive_overloaded_ticks`'s docs. At the ~250ms tick
/// rate this is ~3 seconds of sustained overload before suggesting Low CPU
/// mode - long enough to filter out a single-frame hiccup, short enough to
/// still catch a real problem before the user gives up and starts digging
/// through logs themselves.
const LOW_CPU_SUGGESTION_THRESHOLD_TICKS: u32 = 12;

/// A point-in-time copy of `dsp_core::FrameCounters`'s fields relevant to
/// live diagnostics. Not every field in `FrameCounters` is shown - only the
/// ones a user/operator would actually act on (drops, over/underruns);
/// `frames_processed`/`deadline_misses` already drive the "Engine: ..."
/// status label above these via `classify_status`, so repeating them here
/// as raw counts would be redundant, not additional information.
#[derive(Debug, Clone, Copy, Default)]
struct IoCountersSnapshot {
    dropped_frames: u64,
    input_overruns: u64,
    output_underruns: u64,
}

impl IoCountersSnapshot {
    fn read(counters: &dsp_core::FrameCounters) -> Self {
        use std::sync::atomic::Ordering;
        Self {
            dropped_frames: counters.dropped_frames.load(Ordering::Relaxed),
            input_overruns: counters.input_overruns.load(Ordering::Relaxed),
            output_underruns: counters.output_underruns.load(Ordering::Relaxed),
        }
    }
}

/// One monotonic counter per device-picker role, used to make rapid/
/// double-clicked picks resolve to "whichever one the user picked *last*"
/// instead of "whichever background switch happened to finish last" (see
/// `spawn_device_switch`). `LiveAudioSwitcher::set_*` opens a device and
/// blocks joining the old worker thread, both of unpredictable duration, so
/// two in-flight switches for the same role can otherwise complete in
/// either order.
#[derive(Default)]
struct DeviceSwitchSequences {
    mic_target: Arc<AtomicU64>,
    physical_mic: Arc<AtomicU64>,
    monitor: Arc<AtomicU64>,
    speaker_source: Arc<AtomicU64>,
    real_speaker_output: Arc<AtomicU64>,
}

struct SetupState {
    settings: Settings,
    compat: CompatibilityReport,
    /// `Some(message)` if embedded-BVC-asset extraction failed; see
    /// `Initial::bvc_extraction_error`.
    bvc_extraction_error: Option<String>,
    // Kept only to hand off to `MainState` once the user continues past
    // setup - never read directly by the setup screen itself.
    handles: EngineHandles,
    devices: DeviceList,
    warnings: Vec<String>,
    keepalive: Option<Box<dyn std::any::Any + Send>>,
}

enum Screen {
    Setup(SetupState),
    Main(MainState),
}

#[derive(Debug, Clone)]
pub enum Message {
    Tick,
    /// Anything on the Phone page.
    Phone(phone::PhoneMsg),
    /// A scrollable moved: the next frame is painted whole (see [`repaint`]).
    Scrolled,
    /// The window was closed: end the process at once (see `update`).
    WindowClosed,
    ToggleMicNoise(bool),
    /// "Voice Gate (suppress quiet background voices)" toggled - see
    /// `dsp_core::VoiceGateStage`'s docs.
    ToggleMicVoiceGate(bool),
    /// Echo cancellation (call audio from the speakers removed from the mic).
    ToggleEchoCancel(bool),
    ToggleMicStudio(bool),
    SelectMicStudioPreset(&'static str),
    /// Noise reduction strength of the mic path (label from `ui_logic::NR_STRENGTH_NAMES`).
    SelectNrStrength(&'static str),
    ToggleMicBoost(bool),
    SetMicBoostDb(u8),
    /// Profile / sign-in page: license typed, Apply pressed.
    LicenseInput(String),
    ApplyLicense,
    /// Forget the license on this PC and go back to the sign-in page (the Device Code stays the same).
    SignOut,
    /// The Sign out button: the first click asks, a second within 10 s signs out.
    AskSignOut,
    /// Hide the admin's messages shown so far (up to this number).
    DismissAdminMessage(u32),
    /// Start the update installer the engine downloaded and checked.
    UpdateNow,
    /// Copy this PC's Device Code to the clipboard.
    CopyDeviceCode,
    /// Choose a `.lic` file; its text is read and applied like a pasted license.
    ImportLicenseFile,
    LicenseFileRead(Option<String>),
    /// Activation code typed; Activate pressed; the server's answer (Ok = who the license is for).
    ActivationInput(String),
    Activate,
    Activated(Result<String, String>),
    /// Accent conversion on/off - its own switch, independent of BVC.
    ToggleAccent(bool),
    /// Accent voice picker (label from `accent_onnx::VOICE_CHOICES`).
    SelectAccentVoice(&'static str),
    /// "Re-detect" in Auto: listen to the voice again from scratch.
    RedetectVoice,
    /// Live transcript on/off.
    ToggleTranscript(bool),
    /// Automatic call recording on/off (the engine reads the saved setting).
    ToggleRecordCalls(bool),
    /// Call recording tab: how calls are found (`call_session::METHOD_*`).
    SelectRecordMethod(u8),
    /// "CPU limit" on the Advanced tab (one of `CPU_LIMIT_NAMES`); applies at the next start.
    SelectCpuLimit(&'static str),
    /// VICIdial API fields: server address, API user, this agent's ID, and the password (typed, then saved).
    VicidialUrl(String),
    VicidialApiUser(String),
    VicidialAgentUser(String),
    VicidialPassInput(String),
    SaveVicidialPass,
    /// Empty the transcript box (the saved file is kept).
    ClearTranscript,
    /// "Keep transcripts" choice (a name from `transcript_files::KEEP_NAMES`).
    SelectTranscriptKeep(&'static str),
    /// "Delete all" saved transcripts: the first press asks for a second one.
    DeleteAllTranscripts,
    /// Accent voice "Auto" on/off. On listens to the voice from scratch (the current voice stays until it decides).
    ToggleVoiceAuto(bool),
    /// Accent "My voice" on/off (switching on with no recording opens the recorder).
    ToggleOwnVoice(bool),
    /// "Record my voice": open / close the recorder, record, finish early, preview, use the recording.
    OpenMyVoice,
    CloseMyVoice,
    StartMyVoice,
    StopMyVoiceRecording,
    PlayMyVoice(String),
    StopMyVoicePlayback,
    UseMyVoice,
    SelectMicTarget(DeviceOption),
    SelectPhysicalMic(DeviceOption),
    /// The Bluetooth hint's button: talk on this (non-Bluetooth) mic so the earbuds stay in full-quality listening mode.
    UseTalkMic(DeviceOption),
    ToggleMonitor(bool),
    /// Virtual microphone on/off (Devices page).
    ToggleVirtualMic(bool),
    /// From the bar before sign-in: turn the window into the card, which shows the sign-in screen.
    ShowSignInCard,
    /// "Test my voice": open/close the test screen on the card, start a 20 s recording, finish it early, play one
    /// version (by key) or stop playing.
    OpenVoiceTest,
    CloseVoiceTest,
    StartVoiceTest,
    StopVoiceTestRecording,
    PlayVoiceTest(String),
    StopVoiceTestPlayback,
    SelectMonitorDevice(DeviceOption),
    /// Re-enumerates devices (e.g. after starting VoiceMeter/VB-Cable
    /// *after* ClearSpeak) without restarting the app. See
    /// `LiveDeviceSwitcher::enumerate_devices`.
    RefreshDevices,
    /// Turns BVC and Studio off (RNNoise is left exactly as it
    /// was) - a one-shot action, not a persistent locked "mode": the user
    /// can turn either back on afterward via its own toggle. See
    /// `status_row`'s doc comment for why this exists (BVC's ONNX inference
    /// is the single most CPU-expensive stage; on weak hardware it's the
    /// first thing worth shedding).
    EnableLowCpuMode,
    /// Setup screen: "Continue" / "Continue anyway" clicked.
    ContinueFromSetup,
    /// Picks the BVC backend - Off/Hush/DeepFilterNet/Hush-bpo_v1 (see
    /// `tse_engine::BvcBackend`). An unavailable backend is still shown in
    /// the picker, with a reason line (never a silently-missing option).
    SelectBvcBackend(&'static str),
    /// Speaker-outbound (Pipeline 2) messages - see `tse_engine::SpeakerBvcBackend`'s
    /// docs on why this path's BVC picker is a smaller, separate enum from
    /// the mic path's.
    ToggleSpeakerNoise(bool),
    ToggleSpeakerStudio(bool),
    SelectSpeakerStudioPreset(&'static str),
    /// Loud-sound protection on the call audio (`dsp_core::ShockGuard`).
    ToggleShockGuard(bool),
    /// Low-end PC mode (`perf_governor`).
    TogglePerfAuto(bool),
    /// Show the listening-exposure line and alerts.
    ToggleExposureMeter(bool),
    /// Headset loudness for the exposure estimate (label from `ui_logic::HEADSET_DB_NAMES`).
    SelectHeadsetDb(&'static str),
    SelectSpeakerBvcBackend(&'static str),
    /// Caller-side background voice removal on/off (keeps the chosen model).
    ToggleSpeakerBvc(bool),
    /// Strength of the caller-side Hush (label from `ui_logic::NR_STRENGTH_NAMES`).
    SelectSpeakerNrStrength(&'static str),
    SelectSpeakerSource(DeviceOption),
    SelectRealSpeakerOutput(DeviceOption),
    ToggleSpeakerMasterEnabled(bool),
    /// Switches between the full window and the compact always-on-top bar (persisted).
    ToggleCompact,
    /// Press on the undecorated collapsed bar: drag the window.
    DragWindow,
    /// Call audio on / off (Devices tab): off stops the whole speaker path, on starts it from the saved source.
    ToggleCallAudio(bool),
    /// The card's "Cancel noise": noise removal, background voices and echo removal all on or all off.
    ToggleCancelNoise(bool),
    /// The card's "Refresh": re-reads the device list and puts the microphone and the speakers back on the defaults.
    UseDefaultDevices,
    /// Open the full window on this tab (the quick panel's gear): asks for the settings password first.
    OpenFullAt(Tab),
    /// Password box: the text changed / Enter or Unlock pressed / Cancel pressed.
    PasswordInput(String),
    SubmitPassword,
    CancelPassword,
    SelectTab(Tab),
    /// Mute / unmute the mic path (flips `EngineHandles::mic_master_enabled`); also driven by Ctrl+Shift+M.
    ToggleMute,
    /// "Background voices" on/off without changing which backend is selected (see `update_main`).
    ToggleMicBvc(bool),
    /// Applies one of `ui_logic::PROFILES` through the individual control handlers.
    SelectProfile(&'static str),
    TranscriptSearch(String),
    CopyTranscript,
    ExportTranscript,
    OpenTranscriptFolder,
    /// Call recording tab: play a recording with the PC's player, or show it in its folder.
    PlayRecording(std::path::PathBuf),
    ShowRecording(std::path::PathBuf),
    /// Call recording tab: the CRM form filled from a call's transcript (`call_form`). Open it (the recording's
    /// path), change one field (row, text), save it as checked, copy it all, close it; and the on/off switch.
    OpenCallForm(std::path::PathBuf),
    CallFormEdit(usize, String),
    SaveCallForm,
    CopyCallForm,
    /// Copy one live call form value (during the call).
    CopyLiveValue(String),
    /// Call form tab: change one answer (question key, text), copy every answer, start a new call's form.
    LiveFormEdit(String, String),
    CopyLiveForm,
    LiveFormNewCall,
    /// Call form tab, the questions editor (only when the admin leaves the form to the agent): open it, change a
    /// question's label / type / options / hint, add, remove, move up, start from a preset (true: the CRM form,
    /// false: the built-in form), save, cancel.
    FormEditStart,
    FormEditLabel(usize, String),
    FormEditKind(usize, &'static str),
    FormEditOptions(usize, String),
    FormEditHint(usize, String),
    FormEditAdd,
    FormEditRemove(usize),
    FormEditUp(usize),
    FormEditPreset(bool),
    FormEditSave,
    FormEditCancel,
    /// Fill (or fill again) the form of this recording (its WAV path).
    FillCallForm(std::path::PathBuf),
    CloseCallForm,
    ToggleCallForm(bool),
    ToggleDarkTheme(bool),
    ToggleStartWithWindows(bool),
    ExportLogs,
    /// First click arms, second click (without changing tab) resets processing settings to their defaults.
    ResetDefaults,
    /// Opens VB-Audio's page for the second virtual cable (call audio).
    OpenInstallGuide,
}

const FULL_WINDOW_SIZE: iced::Size = iced::Size::new(940.0, 620.0);

/// Smallest the full window can be dragged to (below ~760 px wide it switches to top tabs).
const MIN_WINDOW_SIZE: iced::Size = iced::Size::new(480.0, 400.0);
/// The small always-on-top window comes in two shapes: the horizontal bar (tray click) and the vertical card (clicking
/// the program; it also hosts the password box that unlocks the full window).
const BAR_WINDOW_SIZE: iced::Size = iced::Size::new(490.0, 84.0);
const CARD_WINDOW_SIZE: iced::Size = iced::Size::new(388.0, 660.0);

/// The incoming-call pop-up, and the phone card with its Calls & contacts panel open.
const POPUP_WINDOW_SIZE: iced::Size = iced::Size::new(372.0, 172.0);
const PHONE_PANEL_WINDOW_SIZE: iced::Size =
    iced::Size::new(softphone::CARD_WIDTH + softphone::PANEL_WIDTH + 8.0, 660.0);

/// The small window's shape: the pop-up, the card (wider with the phone panel open) or the bar.
fn small_size(card: bool, popup: bool, phone_panel: bool) -> iced::Size {
    if popup {
        POPUP_WINDOW_SIZE
    } else if card && phone_panel {
        PHONE_PANEL_WINDOW_SIZE
    } else if card {
        CARD_WINDOW_SIZE
    } else {
        BAR_WINDOW_SIZE
    }
}

/// The phone card shows its panel: phone view and the panel switched on.
fn phone_panel_open(state: &MainState) -> bool {
    state.settings.phone_view && state.settings.phone_panel
}

fn window_size_and_level(compact: bool, size: iced::Size) -> (iced::Size, iced::window::Level) {
    if compact {
        (size, iced::window::Level::AlwaysOnTop)
    } else {
        (FULL_WINDOW_SIZE, iced::window::Level::Normal)
    }
}

/// Moves the window to the bottom-right of the screen, above the taskbar (where the tray icon is).
fn place_panel_task(size: iced::Size) -> iced::Task<Message> {
    iced::window::latest().and_then(move |id| {
        iced::window::monitor_size(id).and_then(move |screen| {
            let x = (screen.width - size.width - 16.0).max(0.0);
            let y = (screen.height - size.height - 64.0).max(0.0);
            iced::window::move_to(id, iced::Point::new(x, y))
        })
    })
}

/// Puts a window of `size` in the middle of the screen (a little above centre, clear of the taskbar).
fn center_task(size: iced::Size) -> iced::Task<Message> {
    iced::window::latest().and_then(move |id| {
        iced::window::monitor_size(id).and_then(move |screen| {
            let x = ((screen.width - size.width) / 2.0).max(0.0);
            let y = ((screen.height - size.height) / 2.0 - 24.0).max(0.0);
            iced::window::move_to(id, iced::Point::new(x, y))
        })
    })
}

/// Where the small window sits: the card in the middle of the screen (the program was clicked), the bar and the
/// call pop-up by the tray.
fn place_small_task(state: &MainState) -> iced::Task<Message> {
    let size = small_size(state.card, state.phone.popup, phone_panel_open(state));
    if state.card && !state.phone.popup {
        center_task(size)
    } else {
        place_panel_task(size)
    }
}

/// Sizes the full window to FULL_WINDOW_SIZE but never larger than the screen allows (room is left for the title bar
/// and the taskbar), then centres it.
fn fit_full_task() -> iced::Task<Message> {
    iced::window::latest().and_then(move |id| {
        iced::window::monitor_size(id).and_then(move |screen| {
            let w = FULL_WINDOW_SIZE.width.min((screen.width - 60.0).max(MIN_WINDOW_SIZE.width));
            let h = FULL_WINDOW_SIZE.height.min((screen.height - 140.0).max(MIN_WINDOW_SIZE.height));
            let x = ((screen.width - w) / 2.0).max(0.0);
            let y = ((screen.height - h) / 2.0 - 24.0).max(0.0);
            iced::Task::batch([iced::window::resize(id, iced::Size::new(w, h)), iced::window::move_to(id, iced::Point::new(x, y))])
        })
    })
}

/// Everything that switches the window between the collapsed bar and the full window: size, always-on-top, title bar,
/// and where it sits (bottom-right by the tray for the bar, centre of the screen for the full window).
fn mode_tasks(state: &mut MainState, compact: bool) -> Vec<iced::Task<Message>> {
    let (size, level) = window_size_and_level(compact, small_size(state.card, state.phone.popup, phone_panel_open(state)));
    // The bar and the card are fixed-size; the full window can be dragged down to MIN_WINDOW_SIZE.
    let min = if compact { size } else { MIN_WINDOW_SIZE };
    let mut tasks = vec![iced::window::latest().and_then(move |id| {
        iced::Task::batch([
            iced::window::set_min_size(id, Some(min)),
            iced::window::resize(id, size),
            iced::window::set_level(id, level),
        ])
    })];
    if state.decorated == compact {
        state.decorated = !compact;
        tasks.push(iced::window::latest().and_then(iced::window::toggle_decorations));
    }
    tasks.push(if compact { place_small_task(state) } else { fit_full_task() });
    tasks
}

/// Opens the full window on `tab`, or - when this window has not been unlocked - shows the password box on the card
/// first (`SubmitPassword` calls this again once the password was right). Asked from the bar, which has no room for a
/// password box, the window turns into the card.
fn open_full(state: &mut MainState, tab: Tab) -> iced::Task<Message> {
    // The Admin Server's policy may say the full window needs no password.
    if !state.unlocked && state.handles.server().no_password {
        state.unlocked = true;
    }
    if !state.unlocked {
        let mut tasks = Vec::new();
        if !state.card || !state.settings.compact_mode {
            state.card = true;
            state.settings.compact_mode = true;
            tasks.extend(mode_tasks(state, true));
        }
        state.password = Some(PasswordPrompt::default());
        state.pending_tab = tab;
        tasks.push(iced::widget::operation::focus(PASSWORD_FIELD_ID));
        return iced::Task::batch(tasks);
    }
    state.password = None;
    state.tab = tab;
    state.reset_armed = false;
    if state.settings.compact_mode {
        state.settings.compact_mode = false;
        persist(&state.settings);
        return iced::Task::batch(mode_tasks(state, false));
    }
    iced::Task::none()
}

/// Three wrong settings passwords, then a one-minute wait; unlocked settings lock again after 5 idle minutes.
const PASSWORD_TRIES: u8 = 3;
const PASSWORD_WAIT: Duration = Duration::from_secs(60);
const ADMIN_IDLE_LOCK: Duration = Duration::from_secs(5 * 60);

/// Seconds left of the wait after too many wrong passwords.
fn password_wait_left(state: &MainState) -> Option<u64> {
    let left = state.pw_wait_until?.saturating_duration_since(std::time::Instant::now());
    (!left.is_zero()).then(|| left.as_secs() + 1)
}

/// The line under the password box: the wait, or how many tries are left.
fn password_error_line(state: &MainState, p: &PasswordPrompt) -> Option<String> {
    if let Some(s) = password_wait_left(state) {
        return Some(format!("Too many wrong tries. Try again in {s} s."));
    }
    if !p.wrong {
        return None;
    }
    Some(match PASSWORD_TRIES.saturating_sub(state.pw_fails) {
        1 => "Wrong password. 1 try left before a 1-minute wait.".to_string(),
        n => format!("Wrong password. {n} tries left before a 1-minute wait."),
    })
}

/// Brings the window to the front.
fn front_task() -> iced::Task<Message> {
    iced::window::latest().and_then(|id| {
        iced::Task::batch([iced::window::set_mode(id, iced::window::Mode::Windowed), iced::window::minimize(id, false), iced::window::gain_focus(id)])
    })
}

/// Turns this window into the incoming-call pop-up (remembering the shape to go back to).
fn show_popup(state: &mut MainState) -> Vec<iced::Task<Message>> {
    if !state.phone.popup {
        if state.settings.compact_mode {
            state.phone.popup_return = Some((state.card, state.settings.phone_view));
        } else {
            state.phone.popup_return = Some((true, true));
        }
        state.unlocked = false;
        state.password = None;
        state.phone.admin_pending = false;
        state.phone.popup = true;
    }
    state.card = true;
    state.settings.compact_mode = true;
    let mut tasks = mode_tasks(state, true);
    tasks.push(front_task());
    tasks
}

/// The Form panel's "Save to call": the agent's answers saved as the checked form of the call's recording.
fn save_live_form(state: &mut MainState) {
    let Some(lf) = state.live_form.as_ref() else { return };
    let note = if lf.in_call {
        "Save it after the call ends (the recording is still running).".to_string()
    } else if let Some(at) = lf.recorded_at {
        let dir = crate::setup::app_data_dir().join("transcripts");
        match crate::transcript_files::recent_recordings(&dir, 5).into_iter().find(|r| r.modified >= at - Duration::from_secs(5)) {
            Some(r) => {
                let shown = crate::call_form::Shown {
                    path: crate::call_form::form_path(&r.path),
                    status: "done".into(),
                    reviewed: true,
                    error: None,
                    rows: lf.form.iter().map(|f| (f.key.clone(), f.label.clone(), lf.value(&f.key))).collect(),
                    options: lf.form.iter().map(|f| f.options.clone()).collect(),
                };
                match crate::call_form::save_shown(&shown, &lf.form) {
                    Ok(()) => {
                        crate::log_info!("[action] call form saved to the call (phone panel)");
                        state.recordings_read_at = None;
                        "Saved to the call.".to_string()
                    }
                    Err(e) => format!("Could not save: {e}"),
                }
            }
            None => "The call's recording is not ready yet. Try again in a moment.".to_string(),
        }
    } else {
        "This call was not recorded, so there is nothing to save it to. Use Copy all.".to_string()
    };
    state.phone.form_note = Some((note, std::time::Instant::now()));
}

/// The engine is the only writer of `settings.json`: send it the window's settings and it saves them.
fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// What the stored token (if any) means for this PC right now.
/// The license can be judged: this PC's identity has been read (it takes a moment after start), or the token is a
/// dev code that does not need it.
fn license_ready() -> bool {
    crate::device_id::code().is_some()
}

fn compute_license(token: &str) -> license::Status {
    if let Some(s) = crate::dev_code::status(token, now_secs()) {
        return s;
    }
    let devices = crate::device_id::texts();
    let token = crate::online_license::best_token(token, &devices, now_secs());
    license::status(&token, &crate::license_key::PUBLIC_KEY, &devices, now_secs())
}

fn persist(settings: &Settings) {
    crate::remote::save_settings(settings);
}

/// Runs a `LiveDeviceSwitcher` call on a background thread rather than
/// inline in `update_main` (iced's UI thread). `LiveAudioSwitcher::set_*`
/// opens a fresh WASAPI device and then blocks joining the *old* worker
/// thread - real hardware log showed that join can take anywhere from the
/// event-wait timeout up to (with `audio-io`'s reconnect-on-failure loop)
/// however long the old thread's in-flight device-open attempt takes to
/// return, which can be much longer than a UI frame. Calling it inline froze
/// the whole window ("Not Responding") on every device switch. `switcher` is
/// `Arc`-shared and `Send + Sync`, so this is safe to run off-thread; any
/// failure is already logged by `LiveAudioSwitcher` itself.
///
/// `seq`/`this_seq`: since each call now races an unpredictable device-open
/// duration on its own thread, two rapid picks for the *same* role (a
/// double-click, or clicking a different device before the first switch
/// finished) could otherwise land in either order - whichever background
/// thread happens to finish last silently wins, even if it was the user's
/// *first* (now-stale) choice. `this_seq` is this call's position in
/// dispatch order; if `seq` has moved past it by the time this runs, a
/// newer request for the same role has already been queued (and will apply
/// its own choice right after), so this stale one is skipped rather than
/// briefly - or permanently - overriding it.
fn spawn_device_switch(
    switcher: Arc<dyn crate::shared::LiveDeviceSwitcher>,
    seq: Arc<AtomicU64>,
    this_seq: u64,
    call: impl FnOnce(&dyn crate::shared::LiveDeviceSwitcher) + Send + 'static,
) {
    std::thread::spawn(move || {
        if seq.load(Ordering::SeqCst) != this_seq {
            return;
        }
        call(switcher.as_ref())
    });
}

/// Bumps `seq` and returns the new value, for `spawn_device_switch`'s
/// `this_seq` argument. Must be called synchronously on the UI thread right
/// before dispatching, so dispatch order and sequence-number order match.
fn next_seq(seq: &AtomicU64) -> u64 {
    seq.fetch_add(1, Ordering::SeqCst) + 1
}

/// Top-level dispatch: routes to whichever screen is currently active, and
/// handles the one-way `Setup -> Main` transition when `update_setup`
/// reports the user is done with the setup screen.
/// Whole-window repaints for PCs that draw in software.
///
/// Without a graphics driver iced can use (old Intel HD drivers, many RustDesk PCs) iced 0.14 draws with tiny-skia
/// and repaints only the parts of the window it thinks changed. While scrolling it misses some, so pieces of the
/// old position stay on screen (text drawn twice, cut-off cards, stripes) until something else repaints them.
/// tiny-skia repaints the whole window whenever the window's background colour differs from the last frame's, so
/// each scroll (and every 2 s, to clear anything left over) moves the background by a step far below what a screen
/// can show. The GPU renderer repaints everything every frame anyway; there this changes nothing.
pub mod repaint {
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

    static GEN: AtomicU32 = AtomicU32::new(0);
    static TICKS: AtomicU32 = AtomicU32::new(0);
    /// Ticks still to paint whole after a scroll: a scroll's last frames can come after its last event.
    static AFTER_SCROLL: AtomicU32 = AtomicU32::new(0);

    /// Each 250 ms tick: whole for the second after a scroll, and every 4th (1 s) anyway.
    pub fn tick() {
        let left = AFTER_SCROLL.load(Relaxed);
        if left > 0 {
            AFTER_SCROLL.store(left - 1, Relaxed);
            whole();
        } else if TICKS.fetch_add(1, Relaxed) % 4 == 3 {
            whole();
        }
    }

    /// The next frame is painted whole.
    pub fn whole() {
        GEN.fetch_add(1, Relaxed);
    }

    /// A scroll: the next frame and the next second's are painted whole.
    pub fn scrolled() {
        whole();
        AFTER_SCROLL.store(4, Relaxed);
    }

    /// `c` moved by an invisible step that is different for each [`whole`] (at most 0.0001; one screen step is
    /// 0.0039). Pure apart from reading the counter.
    pub fn nudge(c: iced::Color) -> iced::Color {
        let step = (GEN.load(Relaxed) % 1000) as f32 * 1e-7;
        iced::Color { b: if c.b > 0.5 { c.b - step } else { c.b + step }, ..c }
    }
}

fn update(screen: &mut Screen, message: Message) -> iced::Task<Message> {
    if matches!(message, Message::Scrolled) {
        repaint::scrolled();
        return iced::Task::none();
    }
    // Another launch of the window (tray "Open", the Start menu) asks this one to come to the front.
    if matches!(message, Message::Tick) {
        repaint::tick();
        if let Screen::Main(state) = screen {
            let mut tasks = Vec::new();
            // Opened from the tray as the quick panel: put it by the tray (bottom-right), once.
            if std::mem::take(&mut state.place_panel) {
                tasks.push(place_small_task(state));
                if state.password.is_some() {
                    tasks.push(iced::widget::operation::focus(PASSWORD_FIELD_ID));
                }
            }
            // First tick of a full window: make sure it fits this screen.
            if std::mem::take(&mut state.fit_full) {
                tasks.push(fit_full_task());
            }
            // Another launch of the window asks this one to come to the front: the tray's single click as the bar,
            // the program itself as the card, "Open full window" as the password box (the full window once unlocked).
            if let Some(mode) = crate::remote::take_show_request() {
                use crate::ipc::ShowMode;
                if mode == ShowMode::Full {
                    tasks.push(open_full(state, Tab::Home));
                } else if mode == ShowMode::Popup {
                    tasks.extend(show_popup(state));
                } else {
                    // Not signed in: the bar has nothing to switch yet, so open the card with the sign-in screen.
                    let card = mode == ShowMode::Card || tabs::needs_sign_in(state);
                    if !state.settings.compact_mode {
                        state.unlocked = false; // leaving the full window locks it again
                    }
                    state.password = None;
                    if !state.settings.compact_mode || state.card != card {
                        state.settings.compact_mode = true;
                        state.card = card;
                        persist(&state.settings);
                        tasks.extend(mode_tasks(state, true));
                    } else {
                        tasks.push(place_small_task(state));
                    }
                }
                tasks.push(iced::window::latest().and_then(|id| {
                    iced::Task::batch([
                        iced::window::set_mode(id, iced::window::Mode::Windowed),
                        iced::window::minimize(id, false),
                        iced::window::gain_focus(id),
                    ])
                }));
            }
            update_main(state, message);
            softphone::tick(state);
            // A call rings while this window is open: the pop-up (or the phone card to the front).
            if std::mem::take(&mut state.phone.ring_started) && state.settings.phone_popup {
                if state.settings.compact_mode && state.card && state.settings.phone_view && !state.phone.popup {
                    tasks.push(front_task());
                } else if state.settings.compact_mode && state.password.is_none() && !state.phone.popup {
                    crate::log_info!("[phone] incoming call: showing the pop-up");
                    tasks.extend(show_popup(state));
                }
            }
            // The admin settings (and the full window) lock again after 5 minutes without a click or a key.
            if state.unlocked && state.last_input.elapsed() >= ADMIN_IDLE_LOCK && !state.handles.server().no_password {
                crate::log_info!("[settings] locked again after 5 minutes without use");
                state.unlocked = false;
                if state.phone.page == phone::Page::Admin {
                    state.phone.page = phone::Page::Settings;
                }
                if !state.settings.compact_mode {
                    state.settings.compact_mode = true;
                    state.card = true;
                    persist(&state.settings);
                    tasks.extend(mode_tasks(state, true));
                }
            }
            return iced::Task::batch(tasks);
        }
    }
    if let Screen::Main(state) = screen {
        state.last_input = std::time::Instant::now();
    }
    if let Message::Phone(p) = &message {
        if let Screen::Main(state) = screen {
            match p {
                // Closing the pop-up that was started for the call closes the window (the engine keeps running).
                phone::PhoneMsg::DismissPopup if state.phone.popup && state.phone.popup_return.is_none() => terminate_process(),
                phone::PhoneMsg::AdminSettings => {
                    if !state.unlocked && state.handles.server().no_password {
                        state.unlocked = true;
                    }
                    if state.unlocked {
                        state.phone.page = phone::Page::Admin;
                        return iced::Task::none();
                    }
                    state.password = Some(PasswordPrompt::default());
                    state.phone.admin_pending = true;
                    return iced::widget::operation::focus(PASSWORD_FIELD_ID);
                }
                phone::PhoneMsg::LockAdmin => {
                    state.unlocked = false;
                    state.phone.page = phone::Page::Settings;
                    return iced::Task::none();
                }
                phone::PhoneMsg::SaveLiveForm => {
                    save_live_form(state);
                    return iced::Task::none();
                }
                p if p.changes_shape() => {
                    let p = p.clone();
                    phone::update(state, p);
                    state.settings.compact_mode = true;
                    let mut tasks = mode_tasks(state, true);
                    tasks.push(front_task());
                    return iced::Task::batch(tasks);
                }
                _ => {}
            }
        }
    }
    if matches!(message, Message::DragWindow) {
        return iced::window::latest().and_then(iced::window::drag);
    }
    if let Message::OpenFullAt(tab) = message {
        if let Screen::Main(state) = screen {
            return open_full(state, tab);
        }
        return iced::Task::none();
    }
    if let Message::PasswordInput(input) = message {
        if let Screen::Main(state) = screen {
            if let Some(p) = &mut state.password {
                p.input = input;
                p.wrong = false;
            }
        }
        return iced::Task::none();
    }
    if matches!(message, Message::CancelPassword) {
        if let Screen::Main(state) = screen {
            state.password = None;
            state.phone.admin_pending = false;
        }
        return iced::Task::none();
    }
    if matches!(message, Message::SubmitPassword) {
        if let Screen::Main(state) = screen {
            if password_wait_left(state).is_some() {
                return iced::Task::none();
            }
            let hash = state.handles.server().password_hash;
            let ok = state.password.as_ref().is_some_and(|p| crate::ui_logic::settings_password_ok_with(&p.input, &hash));
            if ok {
                state.unlocked = true;
                state.pw_fails = 0;
                if std::mem::take(&mut state.phone.admin_pending) {
                    state.password = None;
                    state.phone.page = phone::Page::Admin;
                    crate::log_info!("[settings] admin settings unlocked");
                    return iced::Task::none();
                }
                let tab = state.pending_tab;
                return open_full(state, tab);
            }
            state.pw_fails += 1;
            crate::log_info!("[settings] wrong settings password ({} in a row)", state.pw_fails);
            if state.pw_fails >= PASSWORD_TRIES {
                state.pw_fails = 0;
                state.pw_wait_until = Some(std::time::Instant::now() + PASSWORD_WAIT);
            }
            if let Some(p) = &mut state.password {
                p.input.clear();
                p.wrong = true;
            }
            return iced::widget::operation::focus(PASSWORD_FIELD_ID);
        }
        return iced::Task::none();
    }
    if matches!(message, Message::ToggleCompact) {
        if let Screen::Main(state) = screen {
            if state.settings.compact_mode {
                // Bar / card -> full window: only with the password.
                return open_full(state, Tab::Home);
            }
            // Full window -> the bar: locks the full window again.
            state.unlocked = false;
            state.password = None;
            state.card = false;
            state.settings.compact_mode = true;
            persist(&state.settings);
            return iced::Task::batch(mode_tasks(state, true));
        }
        return iced::Task::none();
    }
    if matches!(message, Message::ImportLicenseFile) {
        return iced::Task::perform(
            async {
                let file = rfd::AsyncFileDialog::new().set_title("Choose your ClearSpeak license file").add_filter("ClearSpeak license", &["lic", "txt"]).pick_file().await?;
                let bytes = file.read().await;
                // A license is a few hundred characters; anything big is not one.
                if bytes.len() > 4096 {
                    return None;
                }
                String::from_utf8(bytes).ok()
            },
            Message::LicenseFileRead,
        );
    }
    if matches!(message, Message::Activate) {
        if let Screen::Main(state) = screen {
            let code = state.activation_input.trim().to_string();
            if code.is_empty() || state.activating {
                return iced::Task::none();
            }
            state.activating = true;
            state.license_note = Some("Activating... ".to_string());
            return iced::Task::perform(
                async move {
                    // The request blocks (network); run it on its own thread and wait without blocking the window.
                    let (tx, rx) = iced::futures::channel::oneshot::channel();
                    std::thread::spawn(move || {
                        let _ = tx.send(crate::online_license::activate(&code));
                    });
                    rx.await.unwrap_or_else(|_| Err("Activation stopped unexpectedly. Try again.".to_string()))
                },
                Message::Activated,
            );
        }
        return iced::Task::none();
    }
    if let Message::Activated(result) = message {
        if let Screen::Main(state) = screen {
            state.activating = false;
            match result {
                Ok(name) => {
                    state.activation_input.clear();
                    state.settings.user_name = name.clone();
                    state.license_status = compute_license(&state.license_token);
                    state.license_note = Some(format!("Activated. Licensed to {name}. ClearSpeak checks in with your organisation's server every few hours."));
                    crate::log_info!("[license] activated online: {}", crate::diag::license_line(&state.license_status, now_secs()));
                    persist(&state.settings);
                }
                Err(e) => state.license_note = Some(e),
            }
        }
        return iced::Task::none();
    }
    if let Message::LicenseFileRead(text) = message {
        if let Screen::Main(state) = screen {
            match text {
                Some(t) => {
                    state.license_input = t.trim().to_string();
                    update_main(state, Message::ApplyLicense);
                }
                None => state.license_note = Some("That file could not be read as a license.".to_string()),
            }
        }
        return iced::Task::none();
    }
    if matches!(message, Message::ShowSignInCard) {
        if let Screen::Main(state) = screen {
            state.password = None;
            state.settings.compact_mode = true;
            state.card = true;
            persist(&state.settings);
            return iced::Task::batch(mode_tasks(state, true));
        }
        return iced::Task::none();
    }
    if matches!(message, Message::CopyDeviceCode) {
        if let Screen::Main(state) = screen {
            return match crate::device_id::code() {
                Some(code) => {
                    state.license_note = Some("Device Code copied. Send it to your admin.".to_string());
                    iced::clipboard::write(code)
                }
                None => {
                    state.license_note = Some("Still reading this PC's details. Try again in a few seconds.".to_string());
                    iced::Task::none()
                }
            };
        }
        return iced::Task::none();
    }
    if matches!(message, Message::CopyLiveForm) {
        if let Screen::Main(state) = screen {
            if let Some(lf) = &state.live_form {
                crate::log_info!("[action] copy the live call form");
                return iced::clipboard::write(lf.copy_text());
            }
        }
        return iced::Task::none();
    }
    if let Message::CopyLiveValue(v) = &message {
        crate::log_info!("[action] copy a live call form value");
        return iced::clipboard::write(v.clone());
    }
    if matches!(message, Message::CopyCallForm) {
        if let Screen::Main(state) = screen {
            if let Some(f) = &state.call_form {
                crate::log_info!("[action] copy a call form");
                state.call_form_note = Some("Copied. Paste it into the CRM.".to_string());
                return iced::clipboard::write(crate::call_form::copy_text(f));
            }
        }
        return iced::Task::none();
    }
    if matches!(message, Message::CopyTranscript) {
        if let Screen::Main(state) = screen {
            let (lines, _) = state.handles.transcript.snapshot(10_000);
            let all: Vec<(u32, String)> = crate::ui_logic::labelled_lines(&lines);
            let shown: Vec<(u32, String)> =
                crate::ui_logic::filter_lines(&all, &state.transcript_query).into_iter().cloned().collect();
            state.transcript_note = Some(if shown.is_empty() {
                "Nothing to copy yet.".to_string()
            } else {
                format!("Copied {} line(s) to the clipboard.", shown.len())
            });
            if !shown.is_empty() {
                return iced::clipboard::write(crate::ui_logic::format_transcript(&shown));
            }
        }
        return iced::Task::none();
    }
    update_inner(screen, message);
    iced::Task::none()
}

/// Closing the window ends only this process: the engine keeps the audio running in the background.
fn terminate_process() -> ! {
    crate::sysutil::terminate_process()
}

fn update_inner(screen: &mut Screen, message: Message) {
    if matches!(message, Message::WindowClosed) {
        crate::log_info!("[clearspeakrt] window closed");
        terminate_process();
    }
    let transition = match screen {
        Screen::Main(state) => {
            update_main(state, message);
            None
        }
        Screen::Setup(setup) => update_setup(setup, message),
    };
    if let Some(main_state) = transition {
        *screen = Screen::Main(main_state);
    }
}

/// Handles the setup screen's messages. There is no background work left to
/// poll here (BVC asset extraction is synchronous and already finished
/// before this screen is ever shown - see `main.rs::bootstrap`), so `Tick`
/// is a no-op on this screen; the only real transition is the user clicking
/// through. Returns `Some(MainState)` exactly then, signalling the
/// top-level `update` to switch screens.
fn update_setup(setup: &mut SetupState, message: Message) -> Option<MainState> {
    match message {
        Message::Tick => None,
        Message::ContinueFromSetup => {
            // Only the compatibility-warning half of the setup screen is
            // ever suppressed by this flag on future launches - a missing
            // model is independently re-checked fresh every launch (see
            // `Settings::setup_acknowledged`'s docs), so "Skip" here never
            // hides a real, currently-true problem, only an
            // already-acknowledged one.
            setup.settings.setup_acknowledged = true;
            persist(&setup.settings);
            Some(MainState::new(
                setup.settings.clone(),
                setup.handles.clone(),
                setup.devices.clone(),
                setup.warnings.clone(),
                setup.keepalive.take(),
            ))
        }
        // Every other message is a Main-screen-only toggle/picker action;
        // the setup screen's `view` never emits these, so this is
        // unreachable in practice, not a silently-swallowed real message.
        _ => None,
    }
}

/// Rebuilds `state.alerts` from the live engine status and logs each problem once when it appears (and once when
/// it clears), so the log and the window always tell the same story.
fn refresh_alerts(state: &mut MainState) {
    use accent_onnx::pipeline::AccentState;
    let h = &state.handles;
    let mut input = crate::ui_logic::AlertInput::default();
    let mut paused = false;
    if state.settings.accent_on {
        let st = h.accent.status();
        match st.state {
            AccentState::Paused => {
                paused = true;
                // No banner for a paused accent: the pause is automatic and recovers by itself.
            }
            AccentState::Unavailable => input.accent_unavailable = Some(st.message),
            _ => {}
        }
    }
    state.accent_paused_ticks = if paused { state.accent_paused_ticks + 1 } else { 0 };
    if h.mic_bvc.is_on() {
        match BvcBackend::from_index(h.bvc_backend.load()) {
            BvcBackend::Hush => {
                input.bvc_unavailable = !h.mic_bvc_available;
                input.bvc_stopped = h.mic_hush_status.as_ref().is_some_and(|s| s.is_bypassed());
            }
            BvcBackend::HushBpoV1 => {
                input.bvc_unavailable = !h.mic_bpo_v1_available;
                input.bvc_stopped = h.mic_bpo_v1_status.as_ref().is_some_and(|s| s.is_bypassed());
            }
            BvcBackend::DeepFilter => input.bvc_unavailable = !h.mic_deep_filter_available,
            BvcBackend::Off => {}
        }
    }
    input.cpu_struggling = state.show_low_cpu_suggestion;
    if tabs::exposure_now(state) && tabs::call_audio_now(state) {
        input.exposure_pct = Some(h.exposure.dose_pct.load());
    }
    input.license_needed =
        license_ready() && matches!(state.license_status, license::Status::Ended | license::Status::SignIn) && !state.clock_wrong;
    input.clock_wrong = state.clock_wrong;
    let rec = h.server().recording_problem;
    input.recording_problem = (!rec.is_empty()).then_some(rec);
    input.engine_disconnected = h.remote.as_ref().is_some_and(|r| !r.connected.load(Ordering::Relaxed));
    let alerts = crate::ui_logic::alerts(&input);
    for a in &alerts {
        if !state.logged_alerts.contains(&a.key) {
            if a.warn {
                crate::log_info!("[clearspeakrt] WARNING: {}", a.text);
            } else {
                crate::log_error!("[clearspeakrt] ALERT: {}", a.text);
            }
            state.logged_alerts.push(a.key);
        }
    }
    let still: Vec<&'static str> = alerts.iter().map(|a| a.key).collect();
    state.logged_alerts.retain(|k| {
        let keep = still.contains(k);
        if !keep {
            crate::log_info!("[clearspeakrt] ALERT cleared: {k}");
        }
        keep
    });
    state.alerts = alerts;
}

/// True when `message` would switch on something the license does not allow (nothing before sign-in, only the licensed
/// features after). Such clicks are ignored; the switches are drawn off and greyed out anyway.
/// What may run: the license's features, narrowed by the Admin Server's policy (no policy: the license alone).
fn feature_allowed(state: &MainState) -> crate::license_gate::Allowed {
    state.handles.server().rules.narrow(crate::license_gate::allowed(&state.license_status))
}

/// The features the admin's policy keeps on (licensed and locked on).
fn feature_forced(state: &MainState) -> crate::license_gate::Allowed {
    state.handles.server().rules.forced(crate::license_gate::allowed(&state.license_status))
}

/// True when `message` would switch off something the admin's policy keeps on. Such clicks are ignored.
/// The Call form tab: the form of the call going on now (or the last one), filled live from the transcript. Works
/// with or without call recording: without it, the call is everything since "New call" (or since the transcript was
/// cleared); with it, each recorded call starts a fresh form and, after the call, the model's answers fill what the
/// patterns could not.
pub(crate) struct LiveForm {
    /// The transcript's line count when this call started: only lines after it are this call's.
    from: usize,
    /// The transcript's total at the last read: nothing is recomputed while it stays the same.
    seen: usize,
    pub(crate) form: Vec<crate::call_form::Field>,
    /// What the patterns (and, after a recorded call, the model) found, by question key.
    pub(crate) found: serde_json::Map<String, serde_json::Value>,
    /// What the agent typed over it, by question key: never overwritten.
    pub(crate) edits: std::collections::BTreeMap<String, String>,
    /// This form belongs to a recorded call (started at this time); after it ends, its model answers are looked for.
    pub(crate) recorded_at: Option<std::time::SystemTime>,
    pub(crate) in_call: bool,
    /// "done" once the model's answers were read for this call.
    pub(crate) model: Option<String>,
    read_at: std::time::Instant,
    model_read_at: std::time::Instant,
}

impl LiveForm {
    fn new(from: usize) -> Self {
        LiveForm {
            from,
            seen: usize::MAX,
            form: crate::call_form::load_form(),
            found: serde_json::Map::new(),
            edits: Default::default(),
            recorded_at: None,
            in_call: false,
            model: None,
            read_at: std::time::Instant::now() - Duration::from_secs(5),
            model_read_at: std::time::Instant::now() - Duration::from_secs(5),
        }
    }

    /// The answer shown for a question: the agent's edit, else what was found.
    pub(crate) fn value(&self, key: &str) -> String {
        if let Some(e) = self.edits.get(key) {
            return e.clone();
        }
        match self.found.get(key) {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(serde_json::Value::Array(a)) => a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", "),
            _ => String::new(),
        }
    }

    /// Every answered question as "Label: value" lines, for pasting into the CRM.
    pub(crate) fn copy_text(&self) -> String {
        self.form.iter().map(|f| (f, self.value(&f.key))).filter(|(_, v)| !v.is_empty()).map(|(f, v)| format!("{}: {v}", f.label)).collect::<Vec<_>>().join("\n")
    }
}

/// Once a second: the patterns over this call's transcript so far, a fresh form when a recorded call starts, and
/// the model's answers once the recorded call's form is filled. Nothing when the form is switched off.
fn update_live_form(state: &mut MainState) {
    let on = crate::call_form::enabled(state.handles.server().rules.call_form, state.settings.call_form_on);
    if !on {
        state.live_form = None;
        return;
    }
    let recording = state.handles.recording().is_some();
    let total_now = state.handles.transcript.since(usize::MAX).0;
    let lf = state.live_form.get_or_insert_with(|| LiveForm::new(if recording { total_now } else { 0 }));
    if recording && !lf.in_call {
        // A recorded call starts: a fresh form for it.
        *lf = LiveForm::new(total_now);
        lf.recorded_at = Some(std::time::SystemTime::now());
        lf.in_call = true;
    } else if !recording && lf.in_call {
        lf.in_call = false;
    }
    if lf.read_at.elapsed() >= Duration::from_secs(1) {
        lf.read_at = std::time::Instant::now();
        let (total, lines, _) = state.handles.transcript.since(lf.from);
        if total < lf.from {
            lf.from = 0; // the transcript was cleared
            lf.seen = usize::MAX;
        }
        if total != lf.seen && lf.model.is_none() {
            lf.seen = total;
            let lines: Vec<crate::call_form::Line> = lines
                .into_iter()
                .map(|l| crate::call_form::Line {
                    side: if l.side == asr_onnx::pipeline::Side::Caller { "Caller".into() } else { "Agent".into() },
                    secs: l.at_secs,
                    text: l.text,
                })
                .collect();
            lf.found = crate::call_form::live_values(&lf.form, &lines);
        }
    }
    // After a recorded call: the model's answers fill the questions still empty (the agent's edits stay).
    if let (Some(at), false, None) = (lf.recorded_at, lf.in_call, &lf.model) {
        if lf.model_read_at.elapsed() >= Duration::from_secs(3) {
            lf.model_read_at = std::time::Instant::now();
            let dir = crate::setup::app_data_dir().join("transcripts");
            let call = crate::transcript_files::recent_recordings(&dir, 3).into_iter().find(|r| r.modified >= at - Duration::from_secs(5));
            if let Some(r) = call {
                let path = crate::call_form::form_path(&r.path);
                if let Some(shown) = crate::call_form::read_shown(&path, &lf.form).filter(|s| s.status != "pending") {
                    for (key, _, v) in shown.rows {
                        let empty = lf.found.get(&key).is_none_or(|x| x.is_null() || x.as_str() == Some(""));
                        if empty && !v.is_empty() {
                            lf.found.insert(key, serde_json::Value::String(v));
                        }
                    }
                    lf.model = Some(shown.status);
                }
            }
        }
    }
}

/// One question in the Call form tab's editor, as typed.
#[derive(Debug, Clone)]
pub(crate) struct DraftQ {
    pub(crate) key: String,
    pub(crate) label: String,
    pub(crate) kind: &'static str,
    /// The choices, comma separated (choice and multi questions).
    pub(crate) options: String,
    /// What the question means, for the model.
    pub(crate) hint: String,
}

fn draft_of(form: &[crate::call_form::Field]) -> Vec<DraftQ> {
    form.iter()
        .map(|f| DraftQ { key: f.key.clone(), label: f.label.clone(), kind: crate::call_form::kind_name(f.kind), options: f.options.join(", "), hint: f.description.clone() })
        .collect()
}

fn form_of(draft: &[DraftQ]) -> Vec<crate::call_form::Field> {
    draft
        .iter()
        .map(|d| crate::call_form::Field {
            key: d.key.clone(),
            label: d.label.clone(),
            kind: crate::call_form::kind_of(d.kind),
            options: d.options.split(',').map(|o| o.trim().to_string()).filter(|o| !o.is_empty()).collect(),
            description: d.hint.clone(),
        })
        .collect()
}

/// The questions editor. The admin's lock is checked here too: the buttons are hidden then, but a click that slips
/// through changes nothing.
fn edit_form(state: &mut MainState, message: Message) {
    if !crate::call_form::form_editable(crate::call_form::admin_mode()) {
        state.form_draft = None;
        state.form_note = Some("Your admin sets the questions.".into());
        return;
    }
    let draft = state.form_draft.get_or_insert_with(|| draft_of(&crate::call_form::load_form()));
    let blank = || DraftQ { key: String::new(), label: String::new(), kind: "text", options: String::new(), hint: String::new() };
    match message {
        Message::FormEditStart => state.form_note = None,
        Message::FormEditLabel(i, v) => {
            if let Some(q) = draft.get_mut(i) {
                q.label = v;
            }
        }
        Message::FormEditKind(i, k) => {
            if let Some(q) = draft.get_mut(i) {
                q.kind = k;
            }
        }
        Message::FormEditOptions(i, v) => {
            if let Some(q) = draft.get_mut(i) {
                q.options = v;
            }
        }
        Message::FormEditHint(i, v) => {
            if let Some(q) = draft.get_mut(i) {
                q.hint = v;
            }
        }
        Message::FormEditAdd => draft.push(blank()),
        Message::FormEditRemove(i) if i < draft.len() => {
            draft.remove(i);
        }
        Message::FormEditUp(i) if i > 0 && i < draft.len() => draft.swap(i, i - 1),
        Message::FormEditPreset(crm) => {
            *draft = draft_of(&if crm { crate::call_form::crm_form() } else { crate::call_form::default_form() });
            state.form_note = Some("Not saved yet: check the questions, then Save.".into());
        }
        Message::FormEditSave => match crate::call_form::save_local_form(&form_of(draft)) {
            Ok(form) => {
                crate::log_info!("[action] call form questions saved ({} questions)", form.len());
                state.form_draft = None;
                state.form_note = Some(format!("Saved {} questions. They are used from the next call.", form.len()));
                if let Some(lf) = state.live_form.as_mut() {
                    if !lf.in_call {
                        lf.form = crate::call_form::load_form();
                        lf.seen = usize::MAX;
                    }
                }
            }
            Err(e) => state.form_note = Some(e),
        },
        Message::FormEditCancel => {
            state.form_draft = None;
            state.form_note = None;
        }
        _ => {}
    }
}

fn blocked_by_policy(state: &MainState, message: &Message) -> bool {
    let f = feature_forced(state);
    let rules = state.handles.server().rules;
    match message {
        // Locked on or off by the admin: the agent's switch does nothing (it is greyed out anyway).
        Message::ToggleTranscript(_) => rules.transcript != crate::license_gate::Mode::Agent,
        Message::ToggleRecordCalls(_) => rules.record != crate::license_gate::Mode::Agent,
        Message::ToggleCallForm(_) => rules.call_form != crate::license_gate::Mode::Agent,
        // The speaker side and the recording choices the admin sets.
        Message::ToggleCallAudio(_) => rules.call_audio != crate::license_gate::Mode::Agent,
        // Picking a source switches call audio on: not while the admin keeps it off.
        Message::SelectSpeakerSource(_) => rules.call_audio == crate::license_gate::Mode::Off,
        Message::ToggleSpeakerNoise(_) => rules.speaker_noise != crate::license_gate::Mode::Agent,
        Message::ToggleSpeakerBvc(_) | Message::SelectSpeakerBvcBackend(_) => rules.speaker_bvc != crate::license_gate::Mode::Agent,
        Message::ToggleSpeakerStudio(_) => rules.speaker_studio != crate::license_gate::Mode::Agent,
        Message::ToggleEchoCancel(_) => rules.echo_cancel != crate::license_gate::Mode::Agent,
        Message::ToggleShockGuard(_) => rules.shock_guard != crate::license_gate::Mode::Agent,
        Message::ToggleExposureMeter(_) => rules.exposure_meter != crate::license_gate::Mode::Agent,
        Message::SelectRecordMethod(_) => state.handles.server().record_method.is_some(),
        Message::SelectTranscriptKeep(_) => state.handles.server().keep_days > 0,
        Message::ToggleMicNoise(false) => f.nc,
        Message::ToggleMicBvc(false) => f.bvc,
        Message::ToggleCancelNoise(false) => f.nc || f.bvc,
        Message::ToggleAccent(false) => f.accent,
        _ => false,
    }
}

fn blocked_by_license(state: &MainState, message: &Message) -> bool {
    let a = feature_allowed(state);
    match message {
        Message::ToggleMicNoise(true) | Message::ToggleSpeakerNoise(true) => !a.nc,
        Message::ToggleMicBvc(true) => !a.bvc,
        Message::ToggleCancelNoise(true) => !a.nc && !a.bvc,
        Message::ToggleAccent(true) => !a.accent,
        _ => false,
    }
}

fn update_main(state: &mut MainState, message: Message) {
    if blocked_by_license(state, &message) {
        state.license_note = Some("Sign in with a license that includes this feature to use it.".to_string());
        return;
    }
    if blocked_by_policy(state, &message) {
        state.license_note = Some("Your admin's rules set this switch.".to_string());
        return;
    }
    match message {
        Message::Scrolled => repaint::whole(), // handled in `update`; here only for completeness
        Message::Phone(p) => phone::update(state, p),
        Message::Tick => {
            phone::tick(state);
            // The Call recording tab's list: re-read every 3 s while it is shown (a small folder listing).
            if state.tab == Tab::Recording && !state.settings.compact_mode && state.recordings_read_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(3)) {
                state.recordings_read_at = Some(std::time::Instant::now());
                state.recent_recordings = crate::transcript_files::recent_recordings(&crate::setup::app_data_dir().join("transcripts"), 20);
            }
            update_live_form(state);
            if let Some(w) = crate::call_form::worker_if_started() {
                w.set_in_call(state.handles.recording().is_some());
            }
            poll_voice_test(&mut state.voice_test);
            poll_voice_test(&mut state.my_voice);
            if let Some(list) = state.handles.device_switcher.take_devices() {
                state.devices = list;
            }
            // Judge the license now, before the alerts and the feature check below read it: reading last tick's
            // result (worked out before this PC's identity was read) switched the accent off at every start.
            state.license_status = if state.clock_wrong { license::Status::Ended } else { compute_license(&state.license_token) };
            refresh_alerts(state);
            // The admin signed this PC out (engine command): do the same as the Sign out button.
            let gen = state.handles.server().sign_out_gen;
            match state.server_sign_out_seen {
                Some(seen) if seen != gen => {
                    state.server_sign_out_seen = Some(gen);
                    update_main(state, Message::SignOut);
                    state.license_note = Some("Your admin signed this PC out.".to_string());
                }
                None => state.server_sign_out_seen = Some(gen),
                _ => {}
            }
            // What the license does not allow is shown off (the engine switches it off too, see `license_gate`).
            // Only once this PC's identity has been read: until then every license looks invalid, and switching
            // the accent off (and saving that) in that first second turned it off at every start.
            // Only the live switch is turned off; the saved choice is kept, so the accent comes back by itself once
            // the license allows it again (saving "off" here left it off after every renewal or clock fix).
            if license_ready() {
                let a = feature_allowed(state);
                // Locked on by the admin: shown on (the engine keeps it on).
                if feature_forced(state).accent && !state.settings.accent_on {
                    state.settings.accent_on = true;
                    persist(&state.settings);
                }
                if !a.accent && state.handles.accent.voice() != 0 {
                    state.handles.accent.set_voice(0);
                } else if a.accent && state.settings.accent_on && state.handles.accent.voice() == 0 {
                    state.handles.accent.set_voice(crate::ui_logic::accent_voice_now(&state.settings, state.handles.voice_auto.gender()));
                }
            }
            // The window mirrors the engine: latency percentiles are computed there and sent over.
            let (percentiles, speaker_percentiles) = match &state.handles.remote {
                Some(live) => (*live.mic_pct.lock().unwrap(), *live.speaker_pct.lock().unwrap()),
                None => (
                    compute_percentiles(state.handles.latency_log.snapshot()),
                    compute_percentiles(state.handles.speaker_latency_log.snapshot()),
                ),
            };
            // "Bypass" here means every mic-path DSP stage is currently
            // off, i.e. the mic pipeline is doing pure passthrough - a
            // reasonable, documented interpretation of `classify_status`'s
            // `bypass` flag, which `dsp_core` leaves for the caller to
            // define.
            let all_off = !state.handles.mic_noise.is_on()
                && !state.handles.mic_bvc.is_on()
                && !state.handles.mic_studio.is_on();
            state.status = classify_status(&percentiles, DEADLINE_NS, all_off);
            state.level = state.handles.level.load();
            state.input_level = state.handles.input_level.load();
            // A clock turned back is caught against the latest time seen (settings file + registry).
            {
                let now = now_secs();
                let seen = state.settings.last_seen_at.max(crate::clock_guard::registry_mark());
                state.clock_wrong = crate::clock_guard::rolled_back(seen, now);
                let (mark, write) = crate::clock_guard::next_mark(seen, now);
                if write {
                    crate::clock_guard::write_registry_mark(mark);
                    if mark > state.settings.last_seen_at {
                        state.settings.last_seen_at = mark;
                        persist(&state.settings);
                    }
                }
            }
            state.license_status = if state.clock_wrong { license::Status::Ended } else { compute_license(&state.license_token) };
            // Signed in or out: this window's log moves to that agent's folder on the share.
            crate::logging::set_person(crate::license_gate::holder_name(&state.license_token).as_deref());
            state.io_counters_snapshot = IoCountersSnapshot::read(&state.handles.counters);

            let speaker_all_off = !state.handles.speaker_noise.is_on()
                && !state.handles.speaker_bvc.is_on()
                && !state.handles.speaker_studio.is_on();
            state.speaker_status = classify_status(&speaker_percentiles, DEADLINE_NS, speaker_all_off);
            state.speaker_io_counters_snapshot = IoCountersSnapshot::read(&state.handles.speaker_counters);

            // Either pipeline being overloaded counts - a user hitting
            // Overloaded on the SPEAKER path deserves the same suggestion
            // as the mic path (see `Message::EnableLowCpuMode`, now updated
            // to relieve both paths at once).
            if state.status == RealtimeStatus::Overloaded || state.speaker_status == RealtimeStatus::Overloaded {
                state.consecutive_overloaded_ticks += 1;
            } else {
                state.consecutive_overloaded_ticks = 0;
            }
            if state.consecutive_overloaded_ticks >= LOW_CPU_SUGGESTION_THRESHOLD_TICKS && !state.settings.perf_auto_on {
                state.show_low_cpu_suggestion = true;
            }
            if let Some(live) = &state.handles.remote {
                let tenths = live.cpu_tenths.load(Ordering::Relaxed);
                state.cpu_percent = (tenths != u32::MAX).then(|| tenths as f32 / 10.0);
                // The engine told us it is quitting (tray > Quit): close with it.
                if live.shutdown.load(Ordering::Relaxed) {
                    terminate_process();
                }
            }
        }
        Message::SelectTab(tab) => {
            state.tab = tab;
            state.reset_armed = false;
            state.delete_transcripts_armed = None;
            // Fresh device list on every page change, so the pickers never offer a headset that was unplugged
            // since the window opened (picking one played to nothing). Asked for without waiting (waiting froze the
            // window for up to 5 s when the engine was busy or away); the Tick picks the answer up.
            state.handles.device_switcher.request_devices();
        }
        Message::ToggleMute => {
            let on = state.handles.mic_master_enabled.is_on();
            state.handles.mic_master_enabled.set(!on);
        }
        Message::ToggleMicBvc(on) => {
            if on {
                // Turning voices on with no backend selected picks Hush; otherwise keep the user's chosen backend.
                let backend = BvcBackend::from_index(state.handles.bvc_backend.load());
                let name = if backend == BvcBackend::Off { BvcBackend::Hush.name() } else { backend.name() };
                update_main(state, Message::SelectBvcBackend(name));
            } else {
                state.handles.mic_bvc.set(false);
                state.settings.mic_bvc_on = false;
                persist(&state.settings);
            }
        }
        // The admin's policy can switch the pre-shift check off.
        Message::OpenVoiceTest => state.voice_test.open = !state.handles.server().hide_preshift,
        Message::CloseVoiceTest => {
            crate::voice_test::stop_playback();
            state.voice_test.playing = None;
            state.voice_test.open = false;
        }
        Message::StartVoiceTest => {
            let vt = &mut state.voice_test;
            vt.results = None;
            vt.playing = None;
            vt.progress = Default::default();
            vt.stalled_ticks = 0;
            match crate::voice_test::start(crate::voice_test::Mode::Check) {
                Ok(()) => {
                    vt.running = true;
                    vt.error = None;
                }
                Err(e) => vt.error = Some(e),
            }
        }
        Message::StopVoiceTestRecording => crate::voice_test::request_stop(crate::voice_test::Mode::Check),
        Message::PlayVoiceTest(key) => {
            let file = state.voice_test.results.as_ref().and_then(|r| r.versions.iter().find(|v| v.key == key)).map(|v| v.file.clone());
            if let Some(file) = file {
                if crate::voice_test::play(&file) {
                    state.voice_test.playing = Some((key, std::time::Instant::now()));
                } else {
                    state.voice_test.error = Some("Could not play the recording on the default speakers.".to_string());
                }
            }
        }
        Message::StopVoiceTestPlayback => {
            crate::voice_test::stop_playback();
            state.voice_test.playing = None;
        }
        Message::SelectProfile(name) => {
            crate::log_info!("[action] profile: {name}");
            if let Some(p) = crate::ui_logic::profile_by_name(name) {
                update_main(state, Message::ToggleMicNoise(p.noise));
                update_main(state, Message::ToggleMicVoiceGate(p.voice_gate));
                update_main(state, Message::ToggleMicStudio(p.studio));
                update_main(state, Message::SelectMicStudioPreset(p.studio_preset));
                update_main(state, Message::SelectBvcBackend(p.bvc_backend));
                if let Some(on) = p.echo {
                    update_main(state, Message::ToggleEchoCancel(on));
                }
                if let Some(on) = p.transcript {
                    update_main(state, Message::ToggleTranscript(on));
                }
                if let Some(on) = p.call_audio {
                    update_main(state, Message::ToggleCallAudio(on));
                }
                if p.call_cleaning == Some(false) {
                    update_main(state, Message::ToggleSpeakerNoise(false));
                    update_main(state, Message::ToggleSpeakerStudio(false));
                    state.handles.speaker_bvc.set(false);
                    state.settings.speaker_bvc_on = false;
                }
                if let Some(on) = p.monitor {
                    update_main(state, Message::ToggleMonitor(on));
                }
                if p.cable_mic {
                    if let Some(device) = crate::device_rules::preferred_mic_target(&state.devices) {
                        update_main(state, Message::SelectMicTarget(device));
                    }
                }
                state.settings.profile = p.name.to_string();
                persist(&state.settings);
            }
        }
        Message::OpenInstallGuide => {
            if let Err(e) = crate::sysutil::open_url("https://vb-audio.com/Cable/") {
                crate::log_error!("[clearspeakrt] {e}");
            }
        }
        Message::TranscriptSearch(query) => state.transcript_query = query,
        Message::ExportTranscript => {
            let (lines, _) = state.handles.transcript.snapshot(10_000);
            let all: Vec<(u32, String)> = crate::ui_logic::labelled_lines(&lines);
            let shown: Vec<(u32, String)> =
                crate::ui_logic::filter_lines(&all, &state.transcript_query).into_iter().cloned().collect();
            let dir = crate::setup::app_data_dir().join("transcripts");
            state.transcript_note = Some(if shown.is_empty() {
                "Nothing to export yet.".to_string()
            } else {
                match crate::sysutil::export_text(&dir, &crate::ui_logic::format_transcript(&shown)) {
                    Ok(path) => format!("Exported to {}", path.display()),
                    Err(e) => e,
                }
            });
        }
        Message::OpenTranscriptFolder => {
            let dir = crate::setup::app_data_dir().join("transcripts");
            state.transcript_note = crate::sysutil::open_folder(&dir).err();
        }
        Message::PlayRecording(path) => {
            crate::log_info!("[action] play a call recording");
            state.recording_note = crate::sysutil::open_file(&path).err();
        }
        Message::ShowRecording(path) => {
            state.recording_note = crate::sysutil::show_in_folder(&path).err();
        }
        Message::OpenCallForm(wav) => {
            crate::log_info!("[action] open a call form");
            let form = crate::call_form::load_form();
            state.call_form = crate::call_form::read_shown(&crate::call_form::form_path(&wav), &form);
            state.call_form_note = state.call_form.is_none().then(|| "This call's form could not be read.".to_string());
        }
        Message::CallFormEdit(i, value) => {
            if let Some(row) = state.call_form.as_mut().and_then(|f| f.rows.get_mut(i)) {
                row.2 = value;
                state.call_form_note = None;
            }
        }
        Message::SaveCallForm => {
            if let Some(f) = state.call_form.as_mut() {
                crate::log_info!("[action] save a call form (checked by the agent)");
                state.call_form_note = Some(match crate::call_form::save_shown(f, &crate::call_form::load_form()) {
                    Ok(()) => {
                        f.reviewed = true;
                        state.recordings_read_at = None; // the list shows "checked" at the next tick
                        "Saved as checked.".to_string()
                    }
                    Err(e) => format!("Could not save: {e}"),
                });
            }
        }
        Message::CopyCallForm | Message::CopyLiveValue(_) | Message::CopyLiveForm => {} // handled in `update` (needs the clipboard task)
        Message::LiveFormEdit(key, v) => {
            if let Some(lf) = state.live_form.as_mut() {
                lf.edits.insert(key, v);
            }
        }
        Message::LiveFormNewCall => {
            let total = state.handles.transcript.since(usize::MAX).0;
            state.live_form = Some(LiveForm::new(total));
            crate::log_info!("[action] call form: new call");
        }
        Message::FormEditStart
        | Message::FormEditLabel(..)
        | Message::FormEditKind(..)
        | Message::FormEditOptions(..)
        | Message::FormEditHint(..)
        | Message::FormEditAdd
        | Message::FormEditRemove(_)
        | Message::FormEditUp(_)
        | Message::FormEditPreset(_)
        | Message::FormEditSave
        | Message::FormEditCancel => edit_form(state, message),
        Message::FillCallForm(wav) => {
            if crate::call_form::enabled(state.handles.server().rules.call_form, state.settings.call_form_on) {
                crate::log_info!("[action] fill a call form");
                let stem = wav.with_extension("");
                crate::call_form::worker().queue(&stem);
                state.call_form = None;
                state.call_form_note = Some("Filling the form: it is ready in about 1-3 minutes (it waits while you are on a call).".to_string());
                state.recordings_read_at = None;
            } else {
                state.call_form_note = Some("Filling the call form is switched off.".to_string());
            }
        }
        Message::CloseCallForm => {
            state.call_form = None;
            state.call_form_note = None;
        }
        Message::ToggleCallForm(on) => {
            crate::log_info!("[action] fill call forms: {}", if on { "on" } else { "off" });
            state.settings.call_form_on = on;
            persist(&state.settings);
        }
        Message::ToggleDarkTheme(on) => {
            state.settings.theme_dark = on;
            persist(&state.settings);
        }
        Message::ToggleStartWithWindows(on) => {
            // The engine owns the Windows sign-in entry and updates it when it saves the settings.
            state.settings.start_with_windows = on;
            state.diag_note = None;
            persist(&state.settings);
        }
        Message::ExportLogs => {
            let app_dir = crate::setup::app_data_dir();
            let dest_dir = crate::sysutil::export_dir(&app_dir);
            let local_log = app_dir.join("clearspeak.log");
            // While a shared log folder works, nothing is written locally (see `logging::share_dirs`); say where the
            // log is rather than "no log file yet". (Not opened from here: an unreachable server can hang for 20+ s,
            // so the note names every folder it may be in, first choice first.)
            if !local_log.is_file() {
                let shares = crate::logging::share_dirs();
                if !shares.is_empty() {
                    let list: Vec<String> = shares.iter().map(|s| s.display().to_string()).collect();
                    state.diag_note = Some(format!("Logs from this PC are saved in {}", list.join(" or ")));
                    return;
                }
            }
            state.diag_note = Some(match crate::sysutil::export_log(&local_log, &dest_dir) {
                Ok(path) => {
                    crate::log_info!("[action] log exported");
                    format!("Log exported to {}", path.display())
                }
                Err(e) => {
                    crate::log_error!("[clearspeakrt] log export failed: {e}");
                    e
                }
            });
        }
        Message::ResetDefaults => {
            if !state.reset_armed {
                state.reset_armed = true;
            } else {
                crate::log_info!("[action] reset all settings to defaults");
                reset_to_defaults(state);
            }
        }
        Message::ToggleMicNoise(on) => {
            state.handles.mic_noise.set(on);
            state.settings.mic_noise_on = on;
            persist(&state.settings);
        }
        Message::ToggleMicVoiceGate(on) => {
            state.handles.mic_voice_gate.set(on);
            state.settings.mic_voice_gate_on = on;
            persist(&state.settings);
        }
        Message::ToggleEchoCancel(on) => {
            state.handles.echo_cancel.set(on);
            state.settings.echo_cancel_on = on;
            persist(&state.settings);
        }
        Message::ToggleMicStudio(on) => {
            state.handles.mic_studio.set(on);
            state.settings.mic_studio_on = on;
            persist(&state.settings);
        }
        Message::SelectMicStudioPreset(name) => {
            if let Some(preset) = crate::shared::studio_preset_from_name(name) {
                let index = studio_preset_to_index(preset);
                state.handles.mic_studio_preset.store(index);
                state.settings.mic_studio_preset = index;
                persist(&state.settings);
            }
        }
        Message::LicenseInput(key) => {
            state.license_input = key;
            state.license_note = None;
        }
        Message::ActivationInput(code) => {
            state.activation_input = code;
            if !state.activating {
                state.license_note = None;
            }
        }
        // Handled before update_main (they start or finish a background task).
        Message::Activate | Message::Activated(_) => {}
        Message::ApplyLicense => {
            let key = state.license_input.trim().to_string();
            let devices = crate::device_id::texts();
            if crate::dev_code::ENABLED && key == crate::dev_code::CODE {
                // Test builds only: everything on for 365 days from the first time the code was entered here.
                let token = crate::dev_code::token(&state.license_token, now_secs());
                state.settings.license_key = crate::dpapi::protect(&token);
                state.license_token = token;
                state.settings.user_name = "Developer (test build)".to_string();
                state.settings.user_email.clear();
                state.license_input.clear();
                state.license_status = compute_license(&state.license_token);
                state.license_note = Some(match &state.license_status {
                    license::Status::Licensed(p) => format!("Test access on: all features for {} more days.", p.exp.saturating_sub(now_secs()).div_ceil(86_400)),
                    _ => "This test code has already been used for 365 days on this PC.".to_string(),
                });
                crate::log_info!("[license] test code entered: {}", crate::diag::license_line(&state.license_status, now_secs()));
                persist(&state.settings);
            } else if devices.is_empty() {
                crate::log_info!("[license] paste rejected: PC details not read yet");
                state.license_note = Some("Still reading this PC's details. Try again in a few seconds.".to_string());
            } else {
                match license::token::verify(&key, &crate::license_key::PUBLIC_KEY, &devices, now_secs()) {
                    // An older license (a copy kept from before a change) must not replace a newer one.
                    Ok(p) if license::token::verify(&state.license_token, &crate::license_key::PUBLIC_KEY, &devices, now_secs()).is_ok_and(|cur| p.iat < cur.iat) => {
                        crate::log_info!("[license] paste rejected: license {} is older than the one already here", p.lid);
                        state.license_note = Some("That license is older than the one already on this PC. Use the newest one your admin sent.".to_string());
                    }
                    Ok(p) => {
                        let replacing = license::token::verify(&state.license_token, &crate::license_key::PUBLIC_KEY, &devices, now_secs()).is_ok();
                        state.settings.license_key = crate::dpapi::protect(&key);
                        state.license_token = key;
                        // Who this is comes from the license the admin made, not from typing.
                        state.settings.user_name = p.name.clone();
                        state.settings.user_email = p.email.clone();
                        state.license_note = Some(if replacing { format!("License updated. Licensed to {}.", p.name) } else { format!("License accepted. Licensed to {}.", p.name) });
                        state.license_input.clear();
                        state.license_status = compute_license(&state.license_token);
                        crate::log_info!(
                            "[license] {} : {}",
                            if replacing { "license updated" } else { "license accepted" },
                            crate::diag::license_line(&state.license_status, now_secs())
                        );
                        persist(&state.settings);
                    }
                    Err(e) => {
                        // The reason only (wrong PC, expired, damaged); never the pasted text.
                        crate::log_info!("[license] paste rejected: {e} ({} characters pasted)", key.len());
                        state.license_note = Some(e.to_string())
                    }
                }
            }
        }
        Message::DismissAdminMessage(n) => state.admin_dismissed = n,
        Message::UpdateNow => {
            if let Some(u) = state.handles.server().update {
                crate::log_info!("[action] update now: ClearSpeak {}", u.version);
                if let Err(e) = crate::server_link::update::launch(&u.path) {
                    state.license_note = Some(format!("Could not start the update: {e}"));
                }
            }
        }
        Message::AskSignOut => {
            if state.sign_out_armed.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(10)) {
                state.sign_out_armed = None;
                update_main(state, Message::SignOut);
            } else {
                state.sign_out_armed = Some(std::time::Instant::now());
            }
        }
        Message::SignOut => {
            crate::log_info!("[license] signed out by the user");
            crate::online_license::forget();
            state.settings.license_key.clear();
            state.license_token.clear();
            state.settings.user_name.clear();
            state.settings.user_email.clear();
            state.license_input.clear();
            state.license_note = Some("Signed out. Paste a license to sign in again.".to_string());
            state.license_status = compute_license(&state.license_token);
            persist(&state.settings);
        }
        Message::SelectSpeakerNrStrength(name) => {
            if let Some(strength) = crate::ui_logic::nr_strength_from_name(name) {
                state.handles.speaker_nr_strength.store(strength);
                state.settings.speaker_nr_strength = strength;
                persist(&state.settings);
            }
        }
        Message::SelectNrStrength(name) => {
            if let Some(strength) = crate::ui_logic::nr_strength_from_name(name) {
                state.handles.mic_nr_strength.store(strength);
                state.settings.mic_nr_strength = strength;
                persist(&state.settings);
            }
        }
        Message::ToggleMicBoost(on) => {
            state.settings.mic_boost_on = on;
            state.handles.mic_boost.store(dsp_core::mic_boost_effective(on, state.settings.mic_boost_db));
            persist(&state.settings);
        }
        Message::SetMicBoostDb(db) => {
            state.settings.mic_boost_db = db.min(dsp_core::MIC_BOOST_MAX_DB);
            // Dragging means "I want this much": switch the boost on (before, a drag with the switch off did nothing).
            state.settings.mic_boost_on = db > 0;
            state.handles.mic_boost.store(dsp_core::mic_boost_effective(state.settings.mic_boost_on, state.settings.mic_boost_db));
            persist(&state.settings);
        }
        Message::ToggleAccent(on) => {
            state.settings.accent_on = on;
            state.handles.accent.set_voice(crate::ui_logic::accent_voice_now(&state.settings, state.handles.voice_auto.gender()));
            persist(&state.settings);
        }
        Message::ToggleTranscript(on) => {
            state.settings.transcript_on = on;
            state.handles.transcript.set_enabled(on);
            persist(&state.settings);
        }
        Message::ToggleRecordCalls(on) => {
            crate::log_info!("[action] record calls automatically: {}", if on { "on" } else { "off" });
            state.settings.record_calls = on;
            persist(&state.settings);
        }
        Message::SelectRecordMethod(m) => {
            crate::log_info!("[action] find calls by: {}", crate::call_session::method_name(m));
            state.settings.record_method = m;
            persist(&state.settings);
        }
        Message::SelectCpuLimit(name) => {
            if let Some(i) = CPU_LIMIT_NAMES.iter().position(|n| *n == name) {
                let tenths = crate::settings::CPU_LIMITS[i];
                if tenths != state.settings.cpu_limit_tenths {
                    crate::log_info!("[action] CPU limit: {} (applies at the next start)", crate::settings::cpu_limit_label(tenths));
                    state.settings.cpu_limit_tenths = tenths;
                    persist(&state.settings);
                }
            }
        }
        Message::VicidialUrl(v) => {
            state.settings.vicidial_url = v;
            persist(&state.settings);
        }
        Message::VicidialApiUser(v) => {
            state.settings.vicidial_api_user = v;
            persist(&state.settings);
        }
        Message::VicidialAgentUser(v) => {
            state.settings.vicidial_agent_user = v;
            persist(&state.settings);
        }
        Message::VicidialPassInput(v) => state.vici_pass_input = v,
        Message::SaveVicidialPass => {
            if state.vici_pass_input.is_empty() {
                state.vici_note = Some("Type the password first.".into());
            } else {
                // Encrypted for this Windows user before it is saved; the typed text is dropped.
                state.settings.vicidial_api_pass = crate::dpapi::protect(&std::mem::take(&mut state.vici_pass_input));
                persist(&state.settings);
                crate::log_info!("[action] VICIdial API password saved");
                state.vici_note = Some("Password saved (encrypted on this PC).".into());
            }
        }
        Message::ClearTranscript => {
            state.handles.transcript.clear();
            crate::remote::send(crate::ipc::ClientMsg::TranscriptClear);
        }
        Message::SelectTranscriptKeep(name) => {
            let days = crate::transcript_files::keep_days(name);
            state.settings.transcript_keep_days = days;
            persist(&state.settings);
            let dir = crate::setup::app_data_dir().join("transcripts");
            let gone = crate::transcript_files::delete_older_than(&dir, days, std::time::SystemTime::now());
            crate::log_info!("[action] keep transcripts: {name} ({gone} older file(s) deleted)");
            state.transcript_note = (gone > 0).then(|| format!("Deleted {gone} transcript file(s) older than {name}."));
        }
        Message::DeleteAllTranscripts if state.handles.recording().is_some() => {
            // Deleting the open recording would lose the rest of the call.
            state.delete_transcripts_armed = None;
            state.transcript_note = Some("A call is being recorded. Delete after it ends.".into());
        }
        Message::DeleteAllTranscripts => {
            if !state.delete_transcripts_armed.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(10)) {
                state.delete_transcripts_armed = Some(std::time::Instant::now());
                state.transcript_note = Some("Press \"Confirm delete all\" within 10 seconds to delete every saved transcript. This cannot be undone.".into());
            } else {
                state.delete_transcripts_armed = None;
                let dir = crate::setup::app_data_dir().join("transcripts");
                let (n, err) = crate::transcript_files::delete_all(&dir);
                crate::log_info!("[action] deleted all saved transcripts ({n} file(s)){}", err.as_deref().map(|e| format!("; {e}")).unwrap_or_default());
                state.handles.transcript.clear();
                crate::remote::send(crate::ipc::ClientMsg::TranscriptClear);
                state.transcript_note = Some(match err {
                    None => format!("Deleted {n} saved transcript file(s)."),
                    Some(e) => format!("Deleted {n} file(s); some could not be deleted ({e})."),
                });
            }
        }
        Message::ToggleVoiceAuto(on) => {
            let on = on && crate::ui_logic::VOICE_AUTO_OFFERED;
            state.settings.accent_voice_auto = on;
            if on {
                // Every switch-on listens from scratch (no earlier answer): the voice in use now stays until the
                // detector decides (~6 s of speech), then the matching voice with the same number is loaded.
                state.handles.voice_auto.relisten.store(true, std::sync::atomic::Ordering::Relaxed);
                crate::remote::send(crate::ipc::ClientMsg::VoiceAutoRelisten);
            } else {
                // Off: back to the hand-picked voice shown in the list.
                state.handles.accent.set_voice(crate::ui_logic::accent_voice_now(&state.settings, None));
            }
            persist(&state.settings);
        }
        Message::RedetectVoice => {
            // "Re-detect" beside the detected voice: forget the answer and listen from scratch (Auto stays on).
            crate::log_info!("[action] accent voice Auto: re-detect");
            state.handles.voice_auto.relisten.store(true, std::sync::atomic::Ordering::Relaxed);
            crate::remote::send(crate::ipc::ClientMsg::VoiceAutoRelisten);
            // Also re-send the settings, so the engine surely has Auto on (it decides when detection runs).
            persist(&state.settings);
        }
        Message::ToggleOwnVoice(on) => {
            // The engine applies it (it holds the recording). With nothing recorded yet, switching on opens the
            // recorder instead; the switch turns on when "Use this voice" is pressed.
            if on && !state.handles.voice_auto.own_ready.load(std::sync::atomic::Ordering::Relaxed) {
                state.my_voice.open = true;
                return;
            }
            state.settings.accent_own_voice = on;
            crate::log_info!("[action] my voice: {}", if on { "on" } else { "off" });
            persist(&state.settings);
        }
        Message::OpenMyVoice => state.my_voice.open = true,
        Message::CloseMyVoice => {
            crate::voice_test::stop_playback();
            let mv = &mut state.my_voice;
            mv.playing = None;
            mv.open = false;
            if !mv.running {
                mv.results = None;
                mv.error = None;
            }
        }
        Message::StartMyVoice => {
            crate::log_info!("[action] my voice: record");
            let mv = &mut state.my_voice;
            mv.results = None;
            mv.playing = None;
            mv.progress = Default::default();
            mv.stalled_ticks = 0;
            match crate::voice_test::start(crate::voice_test::Mode::MyVoice) {
                Ok(()) => {
                    mv.running = true;
                    mv.error = None;
                }
                Err(e) => mv.error = Some(e),
            }
        }
        Message::StopMyVoiceRecording => crate::voice_test::request_stop(crate::voice_test::Mode::MyVoice),
        Message::PlayMyVoice(key) => {
            let file = state.my_voice.results.as_ref().and_then(|r| r.versions.iter().find(|v| v.key == key)).map(|v| v.file.clone());
            if let Some(file) = file {
                // One sound at a time: whatever the pre-shift check was playing stops.
                state.voice_test.playing = None;
                if crate::voice_test::play(&file) {
                    state.my_voice.playing = Some((key, std::time::Instant::now()));
                } else {
                    state.my_voice.error = Some("Could not play the recording on the default speakers.".to_string());
                }
            }
        }
        Message::StopMyVoicePlayback => {
            crate::voice_test::stop_playback();
            state.my_voice.playing = None;
        }
        Message::UseMyVoice => {
            // Hand the fingerprint from the previewed recording to the engine; it saves it for this person.
            let fp = state.my_voice.results.as_ref().map(|r| r.fingerprint.clone()).unwrap_or_default();
            if fp.len() == accent_onnx::FINGERPRINT_LEN {
                crate::log_info!("[action] my voice: use this recording");
                state.handles.voice_auto.own_ready.store(true, std::sync::atomic::Ordering::Relaxed);
                crate::remote::send(crate::ipc::ClientMsg::SetMyVoice(fp));
                state.settings.accent_own_voice = true;
                persist(&state.settings);
                crate::voice_test::stop_playback();
                let mv = &mut state.my_voice;
                mv.playing = None;
                mv.open = false;
                mv.results = None;
            } else {
                state.my_voice.error = Some("This recording has no voice fingerprint. Record again.".to_string());
            }
        }
        Message::SelectAccentVoice(label) => {
            // Only offered while Auto is off: a voice picked by hand is used as it is.
            let Some(i) = accent_onnx::VOICE_CHOICES.iter().position(|l| *l == label) else { return };
            state.settings.accent_voice_auto = false;
            state.settings.accent_voice = i as u8 + 1;
            state.handles.accent.set_voice(crate::ui_logic::accent_voice_now(&state.settings, None));
            persist(&state.settings);
        }
        Message::SelectMicTarget(device) => {
            state.settings.virtual_mic_target_id = Some(device.id.clone());
            persist(&state.settings);
            // Optimistic clear, same reasoning as `SelectSpeakerSource`'s -
            // otherwise "No virtual mic target device selected"/"Failed to
            // start render into the selected virtual-mic-target device"
            // would stay on screen forever, even right after the user just
            // fixed exactly that.
            state.warnings.retain(|w| {
                !w.contains("virtual mic target device selected") && !w.contains("selected virtual-mic-target device")
            });
            // Live switch, not just a next-launch preference: tears down the
            // render thread on the previous virtual-mic-target device (if
            // any) and starts a fresh one on `device.id`, reconnecting the
            // mic pipeline thread's output to a new ring buffer. See
            // `engine::LiveAudioSwitcher::set_virtual_mic_target`. Run off
            // the UI thread - see `spawn_device_switch`.
            let seq = state.device_switch_seqs.mic_target.clone();
            let this_seq = next_seq(&seq);
            spawn_device_switch(state.handles.device_switcher.clone(), seq, this_seq, move |s| {
                s.set_virtual_mic_target(Some(device.id))
            });
        }
        Message::UseTalkMic(device) => {
            crate::log_info!("[action] bluetooth: talk on '{}', earbuds for listening only", device.label);
            update_main(state, Message::SelectPhysicalMic(device));
        }
        Message::SelectPhysicalMic(device) => {
            state.settings.physical_mic_device_id = Some(device.id.clone());
            state.settings.physical_mic_name = Some(device.label.clone());
            persist(&state.settings);
            let seq = state.device_switch_seqs.physical_mic.clone();
            let this_seq = next_seq(&seq);
            spawn_device_switch(state.handles.device_switcher.clone(), seq, this_seq, move |s| {
                s.set_physical_mic(Some(device.id))
            });
        }
        Message::ToggleMonitor(on) => {
            let was_on = state.handles.monitor.is_on();
            state.handles.monitor.set(on);
            state.settings.monitor_enabled = on;
            persist(&state.settings);
            // The monitor device is open only while monitoring is on (see the engine's startup).
            if on != was_on {
                let id = if on { state.settings.monitor_device_id.clone() } else { None };
                let seq = state.device_switch_seqs.monitor.clone();
                let this_seq = next_seq(&seq);
                spawn_device_switch(state.handles.device_switcher.clone(), seq, this_seq, move |s| s.set_monitor_device(id));
            }
        }
        Message::ToggleVirtualMic(on) => {
            state.handles.virtual_mic.set(on);
            state.settings.virtual_mic_on = on;
            persist(&state.settings);
        }
        Message::SelectMonitorDevice(device) => {
            state.settings.monitor_device_id = Some(device.id.clone());
            persist(&state.settings);
            state.warnings.retain(|w| !w.contains("Monitor output device could not be started"));
            let seq = state.device_switch_seqs.monitor.clone();
            let this_seq = next_seq(&seq);
            let on = state.handles.monitor.is_on();
            spawn_device_switch(state.handles.device_switcher.clone(), seq, this_seq, move |s| {
                if on {
                    s.set_monitor_device(Some(device.id))
                }
            });
        }
        Message::ToggleCancelNoise(on) => {
            update_main(state, Message::ToggleMicNoise(on));
            update_main(state, Message::ToggleMicBvc(on));
            update_main(state, Message::ToggleEchoCancel(on));
        }
        Message::UseDefaultDevices => {
            crate::log_info!("[action] use Windows default microphone and speakers");
            state.devices = state.handles.device_switcher.enumerate_devices();
            state.settings.physical_mic_device_id = None;
            state.settings.physical_mic_name = None;
            state.settings.real_speaker_output_device_id = None;
            persist(&state.settings);
            state.warnings.retain(|w| !w.contains("real speaker/headphone output device"));
            // `None` = follow the system default, as at the first launch. Off the UI thread, like every device switch.
            let seq = state.device_switch_seqs.physical_mic.clone();
            let this_seq = next_seq(&seq);
            spawn_device_switch(state.handles.device_switcher.clone(), seq, this_seq, |s| s.set_physical_mic(None));
            let seq = state.device_switch_seqs.real_speaker_output.clone();
            let this_seq = next_seq(&seq);
            spawn_device_switch(state.handles.device_switcher.clone(), seq, this_seq, |s| s.set_real_speaker_output(None));
        }
        Message::RefreshDevices => {
            // Enumeration itself (unlike a device switch) never opens a
            // device or joins a worker thread, so it's cheap and safe to run
            // inline on the UI thread rather than needing
            // `spawn_device_switch`'s background-thread treatment.
            state.devices = state.handles.device_switcher.enumerate_devices();
        }
        Message::EnableLowCpuMode => {
            // Plain `StageToggle::set` calls, same as the individual
            // `ToggleMicBvc`/`ToggleMicStudio` handlers - no pipeline
            // rebuild, glitch-free, matches this app's "every stage is
            // always constructed, toggles just gate whether `.process()` is
            // called" rule. Covers BOTH pipelines - either one can be the
            // actual overload source (see `speaker_status`), and turning
            // off a path the user doesn't currently need is harmless.
            crate::log_info!("[action] low CPU mode: voices/studio off on both paths");
            if state.handles.mic_bvc_available {
                state.handles.mic_bvc.set(false);
                state.settings.mic_bvc_on = false;
            }
            state.handles.mic_studio.set(false);
            state.settings.mic_studio_on = false;
            if state.handles.speaker_bvc_available || state.handles.speaker_deep_filter_available {
                state.handles.speaker_bvc.set(false);
                state.settings.speaker_bvc_on = false;
            }
            state.handles.speaker_studio.set(false);
            state.settings.speaker_studio_on = false;
            persist(&state.settings);
            state.show_low_cpu_suggestion = false;
            state.consecutive_overloaded_ticks = 0;
        }
        Message::ToggleSpeakerMasterEnabled(on) => {
            state.handles.speaker_master_enabled.set(on);
        }
        Message::SelectBvcBackend(name) => {
            if let Some(backend) = bvc_backend_from_name(name) {
                let index = backend.to_index();
                let wants_on = backend != BvcBackend::Off;
                // Same "never silently enable an unavailable backend"
                // rule `ToggleMicBvc` already enforces for Hush, extended
                // to every backend: picking one whose real implementation
                // couldn't be loaded leaves the actual
                // gate off, even though the *selection* is remembered.
                let available = match backend {
                    BvcBackend::Off => true,
                    BvcBackend::Hush => state.handles.mic_bvc_available,
                    BvcBackend::DeepFilter => state.handles.mic_deep_filter_available,
                    BvcBackend::HushBpoV1 => state.handles.mic_bpo_v1_available,
                };
                // The license decides whether it runs; the choice itself is still remembered for when it allows it.
                let licensed = feature_allowed(state).bvc;
                state.handles.bvc_backend.store(index);
                state.handles.mic_bvc.set(wants_on && available && licensed);
                state.settings.mic_bvc_backend = index;
                state.settings.mic_bvc_on = wants_on;
                persist(&state.settings);
            }
        }
        Message::ToggleSpeakerNoise(on) => {
            state.handles.speaker_noise.set(on);
            state.settings.speaker_noise_on = on;
            persist(&state.settings);
        }
        Message::ToggleSpeakerStudio(on) => {
            state.handles.speaker_studio.set(on);
            state.settings.speaker_studio_on = on;
            persist(&state.settings);
        }
        Message::TogglePerfAuto(on) => {
            state.handles.perf_auto.set(on);
            state.settings.perf_auto_on = on;
            persist(&state.settings);
            if on {
                state.show_low_cpu_suggestion = false;
            }
        }
        Message::ToggleShockGuard(on) => {
            state.handles.speaker_shock_guard.set(on);
            state.settings.speaker_shock_guard_on = on;
            persist(&state.settings);
        }
        Message::ToggleExposureMeter(on) => {
            state.settings.exposure_meter_on = on;
            persist(&state.settings);
        }
        Message::SelectHeadsetDb(name) => {
            if let Some(db) = crate::ui_logic::headset_db_from_name(name) {
                state.settings.headset_db_spl = db;
                persist(&state.settings);
            }
        }
        Message::SelectSpeakerStudioPreset(name) => {
            if let Some(preset) = crate::shared::studio_preset_from_name(name) {
                let index = studio_preset_to_index(preset);
                state.handles.speaker_studio_preset.store(index);
                state.settings.speaker_studio_preset = index;
                persist(&state.settings);
            }
        }
        Message::ToggleSpeakerBvc(on) => {
            // On: the model chosen before (Hush when there was none); off: the "Off" backend, as the picker used to do.
            use tse_engine::SpeakerBvcBackend as B;
            let before = B::from_index(state.settings.speaker_bvc_backend);
            let backend = if !on { B::Off } else if before == B::Off { B::Hush } else { before };
            crate::log_info!("[action] caller background voice removal: {}", if on { "on" } else { "off" });
            update_main(state, Message::SelectSpeakerBvcBackend(backend.name()));
        }
        Message::SelectSpeakerBvcBackend(name) => {
            if let Some(backend) = speaker_bvc_backend_from_name(name) {
                let index = backend.to_index();
                let wants_on = backend != tse_engine::SpeakerBvcBackend::Off;
                let available = match backend {
                    tse_engine::SpeakerBvcBackend::Off => true,
                    tse_engine::SpeakerBvcBackend::Hush => state.handles.speaker_bvc_available,
                    tse_engine::SpeakerBvcBackend::DeepFilter => state.handles.speaker_deep_filter_available,
                };
                let licensed = feature_allowed(state).bvc;
                state.handles.speaker_bvc_backend.store(index);
                state.handles.speaker_bvc.set(wants_on && available && licensed);
                state.settings.speaker_bvc_backend = index;
                state.settings.speaker_bvc_on = wants_on;
                persist(&state.settings);
            }
        }
        Message::ToggleCallAudio(on) => {
            state.settings.call_audio_on = on;
            persist(&state.settings);
            // Off stops the whole speaker path (capture, processing, playback); on starts it from the saved source, if
            // there is one. Run off the UI thread like every device switch.
            let source = if on { state.settings.virtual_speaker_source_id.clone() } else { None };
            let seq = state.device_switch_seqs.speaker_source.clone();
            let this_seq = next_seq(&seq);
            spawn_device_switch(state.handles.device_switcher.clone(), seq, this_seq, move |s| {
                s.set_virtual_speaker_source(source)
            });
        }
        Message::SelectSpeakerSource(device) => {
            state.settings.virtual_speaker_source_id = Some(device.id.clone());
            // Choosing a source is asking for call audio.
            state.settings.call_audio_on = true;
            persist(&state.settings);
            // Optimistic clear (same "assume the switch works, log on
            // failure elsewhere" trust the toggles already extend to the
            // rest of this app) - otherwise the startup "no speaker-source
            // device selected" warning would stay on screen forever, even
            // after the user just fixed exactly that.
            state.warnings.retain(|w| !w.contains("speaker-source device selected") && !w.contains("selected speaker-source device"));
            let seq = state.device_switch_seqs.speaker_source.clone();
            let this_seq = next_seq(&seq);
            spawn_device_switch(state.handles.device_switcher.clone(), seq, this_seq, move |s| {
                s.set_virtual_speaker_source(Some(device.id))
            });
        }
        Message::SelectRealSpeakerOutput(device) => {
            state.settings.real_speaker_output_device_id = Some(device.id.clone());
            persist(&state.settings);
            state.warnings.retain(|w| !w.contains("real speaker/headphone output device"));
            let seq = state.device_switch_seqs.real_speaker_output.clone();
            let this_seq = next_seq(&seq);
            spawn_device_switch(state.handles.device_switcher.clone(), seq, this_seq, move |s| {
                s.set_real_speaker_output(Some(device.id))
            });
        }
        // Setup-screen-only messages; unreachable once `Screen::Main` is
        // active (its `view` never emits them), same reasoning as the
        // catch-all in `update_setup`.
        Message::ContinueFromSetup
        | Message::WindowClosed
        | Message::ToggleCompact
        | Message::CopyTranscript
        | Message::CopyDeviceCode
        | Message::ShowSignInCard
        | Message::ImportLicenseFile
        | Message::LicenseFileRead(_)
        | Message::DragWindow
        | Message::PasswordInput(_)
        | Message::SubmitPassword
        | Message::CancelPassword
        | Message::OpenFullAt(_) => {}
    }
}

/// Follows the voice-test helper through its progress file, and ends the "playing" mark when the file has played.
fn poll_voice_test(vt: &mut VoiceTestUi) {
    use crate::voice_test::Phase;
    if let Some((_, since)) = &vt.playing {
        let secs = vt.results.as_ref().map_or(0.0, |r| r.seconds);
        if since.elapsed().as_secs_f32() > secs + 0.3 {
            vt.playing = None;
        }
    }
    if !vt.running {
        return;
    }
    match crate::voice_test::read_progress(vt.mode) {
        Some(p) => {
            vt.stalled_ticks = if p.phase == Phase::Starting { vt.stalled_ticks + 1 } else { 0 };
            match p.phase {
                Phase::Done => {
                    vt.running = false;
                    vt.results = crate::voice_test::read_results(vt.mode);
                    if vt.results.is_none() {
                        vt.error = Some("The test finished but its results could not be read.".to_string());
                    }
                }
                Phase::Failed => {
                    vt.running = false;
                    vt.error = Some(p.error.clone());
                }
                _ => {}
            }
            vt.progress = p;
        }
        None => vt.stalled_ticks += 1,
    }
    // 4 ticks a second: 20 s without the helper ever starting to record.
    if vt.running && vt.stalled_ticks > 80 {
        vt.running = false;
        vt.error = Some("The voice test did not start. Close ClearSpeak from the tray, open it again and retry.".to_string());
        crate::log_error!("[voice-test] the helper never reported progress");
    }
}

/// "Reset to defaults": puts every processing option back to `Settings::default()` live, through the same handlers
/// the controls use. Device choices, the setup acknowledgement and the window preferences (compact, theme) are kept
/// so a reset never breaks the virtual-cable setup.
fn reset_to_defaults(state: &mut MainState) {
    let d = Settings::default();
    let keep = state.settings.clone();
    let mut fresh = d.clone();
    fresh.virtual_mic_target_id = keep.virtual_mic_target_id;
    fresh.virtual_speaker_source_id = keep.virtual_speaker_source_id;
    fresh.call_audio_on = keep.call_audio_on;
    fresh.physical_mic_device_id = keep.physical_mic_device_id;
    fresh.physical_mic_name = keep.physical_mic_name;
    fresh.monitor_device_id = keep.monitor_device_id;
    fresh.real_speaker_output_device_id = keep.real_speaker_output_device_id;
    fresh.setup_acknowledged = keep.setup_acknowledged;
    fresh.compact_mode = keep.compact_mode;
    fresh.minimize_to_tray = keep.minimize_to_tray;
    fresh.theme_dark = keep.theme_dark;
    // Who the user is and how the app starts are not "processing options": a reset must not sign the user out
    // (the engine would switch noise, voices and accent off) or remove the start-with-Windows entry.
    fresh.license_key = keep.license_key;
    fresh.user_name = keep.user_name;
    fresh.user_email = keep.user_email;
    fresh.start_with_windows = keep.start_with_windows;
    fresh.last_seen_at = keep.last_seen_at;
    fresh.first_run_at = keep.first_run_at;
    // Call recording is the BPO's setup, not a sound preference: a reset must not stop recording calls, drop the
    // VICIdial login, or (via a shorter keep time) delete saved recordings at the next start.
    fresh.record_calls = keep.record_calls;
    fresh.call_form_on = keep.call_form_on;
    fresh.record_method = keep.record_method;
    fresh.vicidial_url = keep.vicidial_url;
    fresh.vicidial_api_user = keep.vicidial_api_user;
    fresh.vicidial_api_pass = keep.vicidial_api_pass;
    fresh.vicidial_agent_user = keep.vicidial_agent_user;
    fresh.transcript_keep_days = keep.transcript_keep_days;
    state.settings = fresh;
    state.handles.mic_master_enabled.set(true);
    state.handles.speaker_master_enabled.set(true);
    let preset = |i: u8| STUDIO_PRESET_NAMES[(i as usize).min(STUDIO_PRESET_NAMES.len() - 1)];
    update_main(state, Message::ToggleMicNoise(d.mic_noise_on));
    update_main(state, Message::ToggleMicVoiceGate(d.mic_voice_gate_on));
    update_main(state, Message::ToggleEchoCancel(d.echo_cancel_on));
    update_main(state, Message::ToggleMicStudio(d.mic_studio_on));
    update_main(state, Message::SelectMicStudioPreset(preset(d.mic_studio_preset)));
    update_main(state, Message::SelectBvcBackend(BvcBackend::from_index(d.mic_bvc_backend).name()));
    update_main(state, Message::ToggleAccent(d.accent_on));
    update_main(state, Message::SelectAccentVoice(crate::ui_logic::voice_pick_label(&d)));
    update_main(state, Message::ToggleVoiceAuto(d.accent_voice_auto));
    if state.handles.recording().is_some() {
        // A call is being recorded: its transcript keeps running; only the saved choice is reset.
        state.settings.transcript_on = d.transcript_on;
    } else {
        update_main(state, Message::ToggleTranscript(d.transcript_on));
    }
    update_main(state, Message::ToggleMonitor(d.monitor_enabled));
    update_main(state, Message::ToggleSpeakerNoise(d.speaker_noise_on));
    update_main(state, Message::ToggleSpeakerStudio(d.speaker_studio_on));
    update_main(state, Message::SelectSpeakerStudioPreset(preset(d.speaker_studio_preset)));
    update_main(state, Message::ToggleShockGuard(d.speaker_shock_guard_on));
    update_main(state, Message::TogglePerfAuto(d.perf_auto_on));
    update_main(state, Message::ToggleExposureMeter(d.exposure_meter_on));
    update_main(state, Message::SelectHeadsetDb(crate::ui_logic::headset_db_name(d.headset_db_spl)));
    update_main(
        state,
        Message::SelectSpeakerBvcBackend(tse_engine::SpeakerBvcBackend::from_index(d.speaker_bvc_backend).name()),
    );
    state.reset_armed = false;
    state.diag_note = Some("Settings reset to defaults. Your device choices were kept.".to_string());
    persist(&state.settings);
}

/// Maps a `pick_list`'s selected label back to `tse_engine::BvcBackend` -
/// mirrors `crate::shared::studio_preset_from_name`'s existing pattern for
/// the Studio preset picker.
fn bvc_backend_from_name(name: &str) -> Option<tse_engine::BvcBackend> {
    tse_engine::BvcBackend::ALL.into_iter().find(|b| b.name() == name)
}

/// Same as `bvc_backend_from_name` but for the speaker path's smaller
/// `SpeakerBvcBackend` enum.
fn speaker_bvc_backend_from_name(name: &str) -> Option<tse_engine::SpeakerBvcBackend> {
    tse_engine::SpeakerBvcBackend::ALL.into_iter().find(|b| b.name() == name)
}

/// Every `tse_engine::BvcBackend` name, in `BvcBackend::ALL` order - a
/// plain `[&'static str; 4]` so `pick_list` can borrow it the same way
/// `STUDIO_PRESET_NAMES` already works for the Studio preset picker.
/// Same order as `settings::CPU_LIMITS`.
pub(crate) const CPU_LIMIT_NAMES: [&str; 4] = ["1 core (lightest)", "1.5 cores", "2 cores", "Auto"];

pub(crate) fn cpu_limit_name(tenths: u8) -> &'static str {
    crate::settings::CPU_LIMITS.iter().position(|t| *t == tenths).map_or("1.5 cores", |i| CPU_LIMIT_NAMES[i])
}

const BVC_BACKEND_NAMES: [&str; 4] = [
    BvcBackend::Off.name(),
    BvcBackend::Hush.name(),
    BvcBackend::DeepFilter.name(),
    BvcBackend::HushBpoV1.name(),
];

/// Same as `BVC_BACKEND_NAMES` but for the speaker path's smaller
/// `SpeakerBvcBackend` enum.
const SPEAKER_BVC_BACKEND_NAMES: [&str; 3] = [
    tse_engine::SpeakerBvcBackend::Off.name(),
    tse_engine::SpeakerBvcBackend::Hush.name(),
    tse_engine::SpeakerBvcBackend::DeepFilter.name(),
];

/// One pass/fail line in the setup screen's compatibility list, reusing the
/// same green/red palette `status_ui::status_color` uses for
/// realtime/overloaded so the whole app reads as one consistent color
/// language rather than inventing a second one here.
fn compat_line<'a>(label: &'a str, ok: bool) -> Element<'a, Message> {
    let color = if ok { Color::from_rgb(0.20, 0.75, 0.30) } else { Color::from_rgb(0.85, 0.20, 0.20) };
    let mark = if ok { "\u{2713}" } else { "\u{2717}" };
    row![
        text(mark).size(16).color(color),
        text(label).size(14),
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center)
    .into()
}

fn view_setup(setup: &SetupState) -> Element<'_, Message> {
    let compat_col = column![
        text("System compatibility").size(16),
        compat_line("Operating system (Windows 10/11)", setup.compat.os_ok),
        compat_line("64-bit processor", setup.compat.arch_ok),
        compat_line("Windows audio", setup.compat.com_ok),
    ]
    .spacing(6);

    let mut details_col = column![].spacing(2);
    for d in &setup.compat.details {
        details_col = details_col.push(text(d).size(11).style(text::secondary));
    }

    // BVC's DLL + model bundle are embedded in the binary and self-extract
    // synchronously before this screen is ever shown (see
    // `main.rs::bootstrap`) - there is no download/progress step left, only
    // a one-line confirmation, or a clear error if extraction itself
    // failed (disk full, unwritable %LOCALAPPDATA%, etc.).
    let model_col: Element<'_, Message> = match &setup.bvc_extraction_error {
        None => column![
            text("Voice models").size(16),
            compat_line("Noise and voice models are ready", true),
        ]
        .spacing(6)
        .into(),
        Some(err) => column![
            text("Voice models").size(16),
            compat_line("Couldn't prepare the noise and voice models", false),
            text(err.clone()).size(12).color(Color::from_rgb(0.85, 0.2, 0.2)),
        ]
        .spacing(8)
        .into(),
    };

    let content = column![
        tabs::logo_with_wordmark(setup.settings.theme_dark, 36.0),
        text("A quick check before you start").size(18),
        compat_col,
        details_col,
        iced::widget::rule::horizontal(1),
        model_col,
        iced::widget::rule::horizontal(1),
        text("You can continue anyway. Everything else works normally, and background voice removal will show as unavailable.")
            .size(12)
            .style(text::secondary),
        button(text("Continue")).on_press(Message::ContinueFromSetup),
    ]
    .spacing(16)
    .padding(20);

    scrollable(content).on_scroll(|_| Message::Scrolled).into()
}

fn view(screen: &Screen) -> Element<'_, Message> {
    match screen {
        Screen::Setup(setup) => view_setup(setup),
        Screen::Main(state) if !state.settings.compact_mode && tabs::needs_sign_in(state) => tabs::view_sign_in(state),
        Screen::Main(state) if state.settings.compact_mode && state.phone.popup => softphone::view(state),
        Screen::Main(state) if state.settings.compact_mode && state.card && state.settings.phone_view && !tabs::needs_sign_in(state) => {
            softphone::view(state)
        }
        Screen::Main(state) if state.settings.compact_mode && state.card => tabs::view_card(state),
        Screen::Main(state) if state.settings.compact_mode && tabs::needs_sign_in(state) => tabs::view_bar_sign_in(state),
        Screen::Main(state) if state.settings.compact_mode => tabs::view_bar(state),
        Screen::Main(state) => tabs::view_full(state),
    }
}

/// The title-bar / taskbar icon: 64x64 straight-alpha RGBA rendered from the logo (see `assets/clearspeak.ico`).
fn window_icon() -> Option<iced::window::Icon> {
    const RGBA: &[u8] = include_bytes!("../assets/clearspeak_icon_64.rgba");
    iced::window::icon::from_rgba(RGBA.to_vec(), 64, 64).ok()
}

fn theme(screen: &Screen) -> iced::Theme {
    let dark = match screen {
        Screen::Setup(setup) => setup.settings.theme_dark,
        Screen::Main(state) => state.settings.theme_dark,
    };
    style::theme(dark)
}

fn subscription(screen: &Screen) -> Subscription<Message> {
    let mut subs = vec![
        iced::time::every(Duration::from_millis(250)).map(|_| Message::Tick),
        iced::window::close_requests().map(|_| Message::WindowClosed),
    ];
    // The bar has no title bar and so no close button: Escape closes it (the engine keeps running).
    if matches!(screen, Screen::Main(state) if state.settings.compact_mode) {
        subs.push(iced::keyboard::listen().filter_map(|event| match event {
            iced::keyboard::Event::KeyPressed { key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape), .. } => {
                Some(Message::WindowClosed)
            }
            _ => None,
        }));
    }
    Subscription::batch(subs)
}

/// Runs the window. Blocks until it is closed; the engine (a separate process) keeps running.
pub fn run(initial: Initial) -> iced::Result {
    // This PC's identity for the license check is read in the background (takes a second or two).
    crate::device_id::start_reading();
    let start_popup = initial.start_popup;
    let start_compact = initial.settings.compact_mode || start_popup;
    let start_card = initial.start_card || start_popup;
    let phone_panel = initial.settings.phone_view && initial.settings.phone_panel;
    let (start_size, start_level) = window_size_and_level(start_compact, small_size(start_card, start_popup, phone_panel));
    let cell = RefCell::new(Some(initial));
    iced::application(
        move || {
            let initial = cell.borrow_mut().take().expect("boot is only called once");
            let mut warnings = (*initial.handles.warnings).clone();
            warnings.extend(initial.extra_warnings);

            // Show the setup screen when embedded-BVC-asset extraction
            // failed (always surfaced - never suppressed, since it's a
            // real, currently-true problem each time it happens), or when
            // a compatibility check is failing and the user hasn't already
            // acknowledged that on a previous launch (see
            // `Settings::setup_acknowledged`). Otherwise - the ordinary
            // case, extraction having succeeded instantly and compat
            // checks passing (or already acknowledged) - skip straight to
            // the main screen with no setup UI at all.
            let show_setup = initial.bvc_extraction_error.is_some()
                || (!initial.compat.all_ok() && !initial.settings.setup_acknowledged);

            if show_setup {
                Screen::Setup(SetupState {
                    settings: initial.settings,
                    compat: initial.compat,
                    bvc_extraction_error: initial.bvc_extraction_error,
                    handles: initial.handles,
                    devices: initial.devices,
                    warnings,
                    keepalive: initial.keepalive,
                })
            } else {
                let mut main = MainState::new(initial.settings, initial.handles, initial.devices, warnings, initial.keepalive);
                main.place_panel = initial.panel_at_start || initial.start_popup;
                main.card = initial.start_card || initial.start_popup;
                if initial.start_popup {
                    main.phone.popup = true;
                    main.settings.compact_mode = true;
                }
                if initial.ask_password {
                    main.password = Some(PasswordPrompt::default());
                }
                main.decorated = !main.settings.compact_mode;
                main.fit_full = !main.settings.compact_mode;
                Screen::Main(main)
            }
        },
        update,
        view,
    )
    .title("ClearSpeak")
    .subscription(subscription)
    .theme(theme)
    .exit_on_close_request(false)
    .style(|screen: &Screen, theme: &iced::Theme| {
        let palette = theme.palette();
        let compact = matches!(screen, Screen::Main(state) if state.settings.compact_mode);
        iced::theme::Style {
            // The collapsed bar draws its own rounded background; the window behind it must be see-through.
            background_color: repaint::nudge(if compact { Color::TRANSPARENT } else { palette.background }),
            text_color: palette.text,
        }
    })
    .window(iced::window::Settings {
        size: start_size,
        level: start_level,
        icon: window_icon(),
        decorations: !start_compact,
        transparent: true,
        min_size: Some(if start_compact { start_size } else { MIN_WINDOW_SIZE }),
        // The card and the full window open in the middle of the screen; the tray's bar is placed by the tray.
        position: if start_compact && (!start_card || start_popup) { iced::window::Position::Default } else { iced::window::Position::Centered },
        ..Default::default()
    })
    .run()
}

#[cfg(test)]
mod reset_tests {
    use super::*;

    fn state(settings: Settings) -> MainState {
        let h = EngineHandles::new_from_settings(
            &settings, false, None, false, None, false, None, vec![], false, None, false, None,
        );
        MainState::new(settings, h, DeviceList::default(), vec![], None)
    }

    #[test]
    fn reset_to_defaults_keeps_the_user_signed_in_and_autostart() {
        let mut s = Settings::default();
        s.license_key = "token".into();
        s.user_name = "A".into();
        s.user_email = "a@b.c".into();
        s.start_with_windows = true;
        s.last_seen_at = 1234;
        s.first_run_at = 99;
        s.accent_on = !Settings::default().accent_on;
        let mut st = state(s);
        reset_to_defaults(&mut st);
        let r = &st.settings;
        assert_eq!(r.license_key, "token");
        assert_eq!((r.user_name.as_str(), r.user_email.as_str()), ("A", "a@b.c"));
        assert!(r.start_with_windows);
        assert_eq!((r.last_seen_at, r.first_run_at), (1234, 99));
        assert_eq!(r.accent_on, Settings::default().accent_on, "processing options do reset");
    }
}
