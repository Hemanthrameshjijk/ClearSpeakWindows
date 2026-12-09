//! The background engine process (`clearspeak-engine.exe`): audio pipelines, tray icon, mute hotkey, autostart,
//! settings, and the pipe the window (`clearspeak.exe`) connects to. It has no window of its own, so closing the window
//! never interrupts the audio. See `ipc.rs` for the messages.

use std::fs::File;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::ipc::{self, role, AccentWire, ClientMsg, Flags, Hello, PipeReader, Polled, ServerMsg, Status, TranscriptWire};
use crate::settings::Settings;
use crate::setup::CompatibilityReport;
use crate::shared::{DeviceList, EngineHandles};
use crate::{device_rules, engine, settings, setup, shared};

/// Everything the engine knows once it has started (or failed to start, in which case `handles` are inert).
pub struct Booted {
    pub settings: Settings,
    pub handles: EngineHandles,
    pub devices: DeviceList,
    pub compat: CompatibilityReport,
    pub bvc_extraction_error: Option<String>,
}

/// Builds the engine (audio threads, models, devices) from the saved settings. Never fails outright: if the engine
/// cannot start, inert handles are returned so the window can still say why.
pub fn bootstrap(settings: &settings::Settings) -> Booted {
    let t = std::time::Instant::now();
    let devices = engine::enumerate_devices();
    crate::log_info!(
        "[startup] listed {} microphone(s) and {} output(s) in {} ms",
        devices.capture.len(),
        devices.render.len(),
        t.elapsed().as_millis()
    );

    // Check the saved device choices against what is installed right now: a wrong or unplugged device falls
    // back to automatic instead of silently misrouting audio (a physical mic saved as the call audio source
    // used to play the user's own voice out of the speakers).
    let resolved = device_rules::resolve(settings, &devices, engine::default_virtual_mic_target(&devices));
    for note in &resolved.notes {
        crate::log_info!("[clearspeakrt] devices: {note}");
    }
    if resolved.changed {
        if let Err(e) = settings::save(&resolved.settings) {
            crate::log_error!("[clearspeakrt] failed to save corrected device settings: {e:#}");
        }
    }
    let mic_target = resolved.mic_target.clone();
    // Like the Monitor, the speaker path is never auto-picked: with a single VB-Cable pair the only candidate is
    // "CABLE Output", the other end of the cable the mic path renders into, so the speaker path would capture
    // the user's own processed voice and play it back out of the speakers. It stays off until a separate cable
    // is picked (see docs/VIRTUAL_DEVICES.md).
    // With "Call audio" switched off the speaker path does not start at all (the saved source is kept for later).
    let speaker_source = if resolved.settings.call_audio_on { resolved.speaker_source.clone() } else { None };
    // `None` means "system default output device".
    let real_speaker_output = resolved.real_output.clone();
    let settings = &resolved.settings;

    // Fast, synchronous checks - both cheap enough to redo on every launch
    // rather than caching/skipping them (see `setup::CompatibilityReport`
    // and `Settings::setup_acknowledged` for why a real failure is never
    // permanently suppressed).
    let t = std::time::Instant::now();
    let compat = setup::check_system_compatibility();
    crate::log_info!("[startup] compatibility check in {} ms: {compat:?}", t.elapsed().as_millis());

    // Self-extract the embedded BVC DLL + model into %LOCALAPPDATA% *before*
    // `engine::start` tries to load them - this used to be a manual/
    // download-based step; it is now synchronous and (bytes already being
    // resident in the binary) fast enough to never need a progress UI. A
    // real failure here (disk full, unwritable %LOCALAPPDATA%, etc.) is
    // surfaced to the setup screen rather than crashing - BVC simply stays
    // unavailable, same graceful-degradation pattern as a missing DLL
    // always used to be.
    let bvc_dir = setup::assets_dir();
    let t = std::time::Instant::now();
    // Installed layout (files shipped next to the exe): nothing to extract, and that folder is not writable anyway.
    let bvc_extraction_error = match if bvc_dir == setup::app_data_dir() {
        setup::ensure_bvc_assets_extracted(&bvc_dir).map(|_| ())
    } else {
        Ok(())
    } {
        Ok(()) => None,
        Err(e) => {
            crate::log_error!("[clearspeakrt] WARNING: failed to extract embedded BVC assets: {e:#}");
            Some(format!("{e:#}"))
        }
    };
    crate::log_info!(
        "[startup] model files ready in {} ms ({})",
        t.elapsed().as_millis(),
        if bvc_dir == setup::app_data_dir() { "extracted to app data" } else { "installed next to the program" }
    );

    match engine::start(
        &bvc_dir,
        settings,
        devices.clone(),
        mic_target.as_deref(),
        speaker_source.as_deref(),
        real_speaker_output.as_deref(),
    ) {
        Ok(outcome) => Booted {
            settings: settings.clone(),
            handles: outcome.handles,
            devices: outcome.devices,
            compat,
            bvc_extraction_error,
        },
        Err(e) => {
            crate::log_error!("[clearspeakrt] FATAL: failed to start audio engine: {e:#}");
            // Still bring up the GUI rather than exiting silently: an inert
            // engine handle set makes the failure visible (status stays
            // Bypass, no audio flows) instead of the whole app vanishing
            // with no explanation.
            let handles = shared::EngineHandles::new_from_settings(
                settings,
                false,
                Some("engine failed to start; see stderr log".to_string()),
                false,
                Some("engine failed to start; see stderr log".to_string()),
                false,
                Some("engine failed to start; see stderr log".to_string()),
                vec![format!("Audio engine failed to start: {e:#}")],
                false,
                Some("engine failed to start; see stderr log".to_string()),
                false,
                Some("engine failed to start; see stderr log".to_string()),
            );
            Booted {
                settings: settings.clone(),
                handles,
                devices,
                compat,
                bvc_extraction_error,
            }
        }
    }
}


/// A mutex named `name` stays alive as long as the process; if it already exists, another copy is running.
pub fn another_instance_running(name: &str) -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateMutexW(attrs: *const u8, initial_owner: i32, name: *const u16) -> isize;
        fn GetLastError() -> u32;
    }
    const ERROR_ALREADY_EXISTS: u32 = 183;
    let name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    // The handle is intentionally never closed: the OS releases it when the process ends.
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    handle != 0 && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS
}

type SharedWriter = Arc<Mutex<File>>;

struct Host {
    handles: EngineHandles,
    settings: Mutex<Settings>,
    devices: DeviceList,
    compat: CompatibilityReport,
    bvc_extraction_error: Option<String>,
    /// Every connected window, so a quit can tell them all.
    writers: Mutex<Vec<SharedWriter>>,
    cpu_tenths: AtomicU32,
    /// The call being recorded now (shown in the window); its seconds come from the recorder.
    recording: Mutex<Option<ipc::RecordingWire>>,
    /// One line about how calls are being found (Call recording tab).
    record_signal: Mutex<String>,
    /// The built-in phone (`None` if it could not start).
    phone: Option<Arc<sip_phone::Phone>>,
}

/// Automatic call recording, once a second on the engine's tick thread: asks `call_session` what to do and does it
/// (recorder, transcript, log). The caller's number goes into the file names and the transcript header only, never
/// into the log.
#[derive(Default)]
struct AutoRecord {
    session: crate::call_session::Session,
    vicidial: crate::vicidial::VicidialWatch,
    screen: crate::vicidial_screen::ScreenWatch,
    armed: Option<bool>,
    method: Option<u8>,
    /// The transcript was switched on for the calls (not by the agent): it goes off again after the call.
    transcript_auto: bool,
    transcript_off_from: Option<std::time::Instant>,
    /// Time stamp of the call being recorded, for the log.
    stamp: String,
    password_checked: bool,
    /// Recording was switched off: the transcript leaves call mode only once the last call's lines are written.
    call_mode_off_pending: bool,
    /// The call app whose own sound is captured as the caller (no cable or driver), and when it was last seen on the
    /// microphone.
    caller_app: Option<(u32, std::time::Instant)>,
    /// The call being recorded: its files (without extension) and start (unix ms), queued for an Admin Server when it
    /// ends (`server_link::recordings`; nothing without a server).
    recorded: Option<(std::path::PathBuf, u64, String)>,
    /// The recording's id is also a call's (it started during that call, or the call started during it and took its
    /// id): no other call may take it.
    recorded_id_taken: bool,
    /// The id of the call `call_log` sees now: a recording started during it takes the same id.
    call_id_now: Option<String>,
    /// Calls that ended (their files without extension, and when): their CRM form is filled once the transcript's last
    /// lines are written (`call_form`).
    form_due: Vec<(std::path::PathBuf, String, std::time::Instant)>,
}

/// The call app let go of the microphone (hold, or the call ended): keep capturing its sound this long, so a hold
/// does not stop and restart the capture.
const CALLER_APP_GRACE: Duration = Duration::from_secs(20);

impl AutoRecord {
    /// No cable or driver for the call audio: capture the call app's own sound as the caller (recording and
    /// transcript only), while recording is on and the app is on the microphone (plus a short grace).
    fn caller_app_tick(&mut self, host: &Host, on: bool) {
        let now = std::time::Instant::now();
        match on.then(|| crate::call_log::pick_call_app(&crate::call_log::mic_user_pids())).flatten() {
            Some((pid, _)) => self.caller_app = Some((pid, now)),
            None => {
                if !on || self.caller_app.is_some_and(|(_, seen)| now.duration_since(seen) > CALLER_APP_GRACE) {
                    self.caller_app = None;
                }
            }
        }
        host.handles.device_switcher.set_caller_app(self.caller_app.map(|(pid, _)| pid));
    }

    /// Before `call_log` decides this second's call: VICIdial's answer and whether only the softphone's line counts
    /// ("eyeBeam call"). VICIdial is asked whenever it is the chosen method, recording on or off: talk time needs it
    /// too (the same once-a-second reading as while recording).
    fn call_signals(&mut self, host: &Host, settings: &settings::Settings) -> (Option<crate::vicidial::AgentState>, bool) {
        use crate::call_session::{METHOD_API, METHOD_EYEBEAM, METHOD_SCREEN};
        if !self.password_checked {
            self.password_checked = true;
            protect_vicidial_password(host);
        }
        let method = crate::server_link::live().record_method.unwrap_or(settings.record_method);
        self.vicidial.set_config(if method == METHOD_API { crate::vicidial::Config::from_settings(settings) } else { None });
        self.screen.set_on(method == METHOD_SCREEN);
        let state = match method {
            METHOD_SCREEN => self.screen.state(),
            METHOD_API => self.vicidial.state(),
            _ => None,
        };
        (state, method == METHOD_EYEBEAM)
    }

    /// The id of the recording going on, while no call has taken it: the next call to start takes it.
    fn unclaimed_id(&self) -> Option<String> {
        self.recorded.as_ref().filter(|_| !self.recorded_id_taken).map(|r| r.2.clone())
    }

    /// After `call_log` decided: a call that took the recording's id.
    fn note_call(&mut self, call_id: Option<&str>) {
        if call_id.is_some() && self.recorded.as_ref().map(|r| r.2.as_str()) == call_id {
            self.recorded_id_taken = true;
        }
    }

    fn second(&mut self, host: &Host, calls: &mut crate::call_log::CallTracker, apps: &[String], vstate: Option<crate::vicidial::AgentState>) {
        let h = &host.handles;
        let settings = host.settings.lock().unwrap().clone();
        let rules = crate::server_link::live().rules;
        // The Admin Server may lock recording on or off; otherwise the agent's own switch.
        let on = crate::license_gate::locked_or(rules.record, settings.record_calls);
        self.call_id_now = calls.call_id().map(str::to_string);
        // The caller's side is also needed while a supervisor listens, recording on or off.
        self.caller_app_tick(host, on || crate::server_link::listen::active());
        if self.armed != Some(on) {
            if !on {
                // The warning about the last recording no longer applies once recording is off.
                crate::server_link::update_live(|l| l.recording_problem.clear());
            }
            self.armed = Some(on);
            h.recorder.set_armed(on);
            h.transcript.set_preload(on);
            if on {
                h.transcript.set_call_mode(true);
            }
            // Off: call mode stays until the current call's last lines are written (see the end of this function).
            self.call_mode_off_pending = !on;
            crate::log_info!("[call] automatic call recording: {}", if on { "on" } else { "off" });
        }
        use crate::call_session::{METHOD_API, METHOD_SCREEN};
        let live = crate::server_link::live();
        // The Admin Server may set how calls are found and which sides the file keeps.
        let method = live.record_method.unwrap_or(settings.record_method);
        h.recorder.set_sides(live.record_sides);
        if self.method != Some(method) {
            // Changed mid-call: the new method's signals cannot end a call the old one started, so end it now.
            if self.method.is_some() {
                for a in self.session.stop_now() {
                    self.apply(host, a);
                }
            }
            self.method = Some(method);
            crate::log_info!("[call] calls are found by: {}", crate::call_session::method_name(method));
        }
        let api_set_up = crate::vicidial::Config::from_settings(&settings).is_some();
        // The lines (an app holding the mic) seen by `call_log` this second: recording follows them as before.
        let all_events = calls.line_mut(false).take_events();
        let softphone_events = calls.line_mut(true).take_events();
        let _ = calls.take_events(); // the calls' own events: talk time only
        let softphone_apps: Vec<String> = apps.iter().filter(|a| crate::call_session::is_softphone(a)).cloned().collect();
        let eyebeam = method == crate::call_session::METHOD_EYEBEAM;
        // VICIdial is read for talk time even with recording off; recording only uses it while on.
        let vstate = if on && matches!(method, METHOD_API | METHOD_SCREEN) { vstate } else { None };
        let routed = h.recorder.caller_audio_flowing();
        let mut line: String = if eyebeam && on {
            if calls.line(true).open() {
                "eyeBeam call in progress.".into()
            } else {
                "Waiting for an eyeBeam call (noticed when eyeBeam opens the microphone).".into()
            }
        } else {
            signal_line(on, method, api_set_up, vstate.as_ref(), routed)
        };
        if on && h.caller_from_app.load(std::sync::atomic::Ordering::Relaxed) != 0 {
            let app = apps.iter().find(|a| crate::call_session::is_softphone(a)).or(apps.first()).map_or("the call app", |a| a.as_str());
            line.push_str(&format!(" The caller is captured from {app} directly (no second cable needed)."));
        }
        // The built-in phone: a call that is answered (talking or on hold) is recorded, with the caller's number.
        let phone = host.phone.as_ref().map(|p| p.snapshot()).unwrap_or_default();
        let phone_line = phone.lines.iter().find(|l| l.state == sip_phone::LineState::Connected).or_else(|| phone.lines.iter().find(|l| l.state == sip_phone::LineState::Held));
        if on && phone_line.is_some() {
            line = "ClearSpeak phone: call in progress.".into();
        }
        *host.record_signal.lock().unwrap() = line;
        let actions = self.session.tick(&crate::call_session::Inputs {
            phone: phone_line.map(|l| crate::call_session::PhoneCall { number: &l.remote, held: phone.all_held() }),
            record_calls: on,
            mic_events: if eyebeam { &softphone_events } else { &all_events },
            mic_in_call: calls.line(eyebeam).open(),
            mic_apps: if eyebeam { &softphone_apps } else { apps },
            vicidial: vstate.as_ref(),
            // eyeBeam's own start and end decide; the caller side is still recorded when it is routed.
            caller_routed: routed && !eyebeam,
            caller_heard_secs_ago: h.recorder.caller_heard_secs_ago(),
        });
        for a in actions {
            self.apply(host, a);
        }
        // After the call: the transcript goes off once its last sentence is written (or after a minute at most).
        if let Some(t0) = self.transcript_off_from {
            let waited = t0.elapsed();
            if (waited >= Duration::from_secs(3) && h.transcript.pending() == 0) || waited >= Duration::from_secs(60) {
                self.transcript_off_from = None;
                // Not if the agent switched the live transcript on meanwhile.
                if std::mem::take(&mut self.transcript_auto) && !crate::license_gate::locked_or(rules.transcript, settings.transcript_on) {
                    h.transcript.set_enabled(false);
                }
            }
        }
        // Call forms: once a finished call's transcript is written (or after a minute at most), its form is filled
        // between calls. Not when the agent switched forms off, or the call has no transcript (transcription off).
        if !self.form_due.is_empty() {
            let written = h.transcript.pending() == 0;
            for (stem, call_id, t0) in std::mem::take(&mut self.form_due) {
                let waited = t0.elapsed();
                if !((waited >= Duration::from_secs(3) && written) || waited >= Duration::from_secs(60)) {
                    self.form_due.push((stem, call_id, t0));
                } else if crate::call_form::enabled(rules.call_form, settings.call_form_on) && asr_onnx::pipeline::stem_with(&stem, "jsonl").exists() {
                    crate::call_form::worker().queue_call(&stem, &call_id);
                }
            }
        }
        if let Some(w) = crate::call_form::worker_if_started() {
            w.set_in_call(self.session.recording());
        }
        if self.call_mode_off_pending && self.transcript_off_from.is_none() && !self.session.recording() && h.transcript.pending() == 0 {
            self.call_mode_off_pending = false;
            h.transcript.set_call_mode(false);
        }
    }

    fn apply(&mut self, host: &Host, action: crate::call_session::Action) {
        use crate::call_session::Action;
        let h = &host.handles;
        let mut wire = host.recording.lock().unwrap();
        match action {
            Action::Start { app, number, pre_roll_secs } => {
                self.stamp = asr_onnx::pipeline::local_stamp();
                let dir = setup::app_data_dir().join("transcripts");
                let stem = dir.join(crate::call_session::file_stem(&self.stamp, &app, number.as_deref()));
                h.recorder.start(asr_onnx::pipeline::stem_with(&stem, "wav"), pre_roll_secs);
                let start_ms = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0))
                    .saturating_sub(pre_roll_secs as u64 * 1000);
                // The call's own id when call_log already sees the call, so its summary, recording and transcript match.
                // Otherwise a new id, which the next call to start takes (`unclaimed_id`).
                self.recorded_id_taken = self.call_id_now.is_some();
                let call_id = self.call_id_now.clone().unwrap_or_else(crate::server_link::outbox::uuid);
                self.recorded = Some((stem.clone(), start_ms, call_id));
                let mut header = format!("Call {}  App: {app}", self.stamp);
                if let Some(n) = &number {
                    header.push_str(&format!("  Caller: {n}"));
                }
                // Timed like the WAV: from the start of its pre-roll.
                h.transcript.begin_call(stem, &header, pre_roll_secs as u32);
                self.transcript_off_from = None;
                // A call's transcript, unless the Admin Server locked transcription off.
                if !h.transcript.enabled() && crate::server_link::live().rules.transcript != crate::license_gate::Mode::Off {
                    h.transcript.set_enabled(true);
                    self.transcript_auto = true;
                }
                let caller_side = h.recorder.caller_audio_flowing();
                crate::log_info!(
                    "[call] recording started: {} in {app}, {}{}",
                    self.stamp,
                    if number.is_some() { "caller's number known" } else { "no caller number" },
                    if caller_side { "" } else { " - call audio does not reach ClearSpeak, so only the agent's side is recorded" }
                );
                *wire = Some(ipc::RecordingWire { app, secs: 0, paused: false, caller_side });
            }
            Action::Pause => {
                h.recorder.pause();
                h.transcript.pause_call();
                crate::log_info!("[call] recording paused (on hold): {}", self.stamp);
                if let Some(w) = wire.as_mut() {
                    w.paused = true;
                }
            }
            Action::Resume => {
                h.recorder.resume();
                h.transcript.resume_call();
                crate::log_info!("[call] recording resumed: {}", self.stamp);
                if let Some(w) = wire.as_mut() {
                    w.paused = false;
                }
            }
            Action::Stop => {
                // Read before the stop: the writer resets the counts with the next recording.
                let secs = h.recorder.recording_secs().unwrap_or(0);
                let sound = h.recorder.side_sound_secs();
                h.recorder.stop();
                h.transcript.end_call();
                crate::log_info!("[call] recording stopped: {} ({secs} s; sound: agent {} s, caller {} s)", self.stamp, sound[0], sound[1]);
                let check = crate::call_recorder::check_sides(secs, sound, crate::server_link::live().record_sides);
                if let Some((kind, why)) = &check {
                    crate::log_error!("[call] {why}");
                    crate::server_link::outbox::add("error", crate::server_link::events::error(kind, why));
                }
                if secs >= crate::call_recorder::CHECK_AFTER_SECS {
                    let text = check.map(|(kind, why)| crate::call_recorder::side_fix(kind, &why)).unwrap_or_default();
                    crate::server_link::update_live(|l| l.recording_problem = text);
                }
                if let Some((stem, start_ms, call_id)) = self.recorded.take() {
                    crate::server_link::recordings::queue_call(&stem, start_ms, &call_id);
                    self.form_due.push((stem, call_id, std::time::Instant::now()));
                }
                if self.transcript_auto {
                    self.transcript_off_from = Some(std::time::Instant::now());
                }
                *wire = None;
            }
        }
    }
}

/// What the Call recording tab says about the chosen method right now.
fn signal_line(on: bool, method: u8, api_set_up: bool, state: Option<&crate::vicidial::AgentState>, routed: bool) -> String {
    use crate::call_session::{METHOD_API, METHOD_SCREEN};
    use crate::vicidial::AgentState;
    if !on {
        return "Off: calls are not recorded.".into();
    }
    let fallback = if routed {
        "the caller's voice is used meanwhile"
    } else {
        "the microphone is used meanwhile (call audio is not set up)"
    };
    match (method, state) {
        (METHOD_SCREEN | METHOD_API, Some(AgentState::InCall { .. })) => "VICIdial: customer connected.".into(),
        (METHOD_SCREEN | METHOD_API, Some(AgentState::NoCustomer(_))) => "VICIdial: waiting for a customer.".into(),
        (METHOD_SCREEN, None) => format!("VICIdial page not found - open it in the browser, on the visible tab; {fallback}."),
        (METHOD_API, None) if !api_set_up => format!("VICIdial API not set up - fill in all four fields; {fallback}."),
        (METHOD_API, None) => format!("VICIdial is not answering; {fallback}."),
        _ if routed => "Call audio reaches ClearSpeak: a recording starts when the caller is heard.".into(),
        _ => "Call audio is not set up: a recording starts when a call app opens the microphone (only your side is recorded).".into(),
    }
}

/// An admin may type the VICIdial API password into settings.json as plain text: encrypt it for this Windows user.
fn protect_vicidial_password(host: &Host) {
    let mut s = host.settings.lock().unwrap();
    if s.vicidial_api_pass.is_empty() || s.vicidial_api_pass.starts_with("dpapi1:") {
        return;
    }
    s.vicidial_api_pass = crate::dpapi::protect(&s.vicidial_api_pass);
    match settings::save(&s) {
        Ok(()) => crate::log_info!("[vicidial] API password encrypted in the settings file"),
        Err(e) => crate::log_error!("[vicidial] could not save the encrypted API password: {e:#}"),
    }
}

/// What this connection has already been told about the transcript.
#[derive(Default)]
struct TxState {
    sent_lines: usize,
    /// The transcript's clear count when lines were last sent.
    clear_gen: u32,
}

impl Host {
    fn hello(&self) -> Hello {
        let h = &self.handles;
        Hello {
            version: ipc::PROTOCOL_VERSION,
            settings: self.settings.lock().unwrap().clone(),
            devices: self.devices.clone(),
            compat: self.compat.clone(),
            bvc_extraction_error: self.bvc_extraction_error.clone(),
            flags: Flags {
                mic_bvc_available: h.mic_bvc_available,
                mic_bvc_reason: h.mic_bvc_unavailable_reason.clone(),
                speaker_bvc_available: h.speaker_bvc_available,
                speaker_bvc_reason: h.speaker_bvc_unavailable_reason.clone(),
                speaker_deep_filter_available: h.speaker_deep_filter_available,
                speaker_deep_filter_reason: h.speaker_deep_filter_unavailable_reason.clone(),
                mic_deep_filter_available: h.mic_deep_filter_available,
                mic_deep_filter_reason: h.mic_deep_filter_unavailable_reason.clone(),
                mic_bpo_v1_available: h.mic_bpo_v1_available,
                mic_bpo_v1_reason: h.mic_bpo_v1_unavailable_reason.clone(),
                has_hush_status: h.mic_hush_status.is_some(),
                has_bpo_status: h.mic_bpo_v1_status.is_some(),
                warnings: (*h.warnings).clone(),
            },
        }
    }

    fn status(&self, tx: &mut TxState) -> Status {
        use accent_onnx::pipeline::AccentState;
        use asr_onnx::pipeline::TranscriptState;
        let h = &self.handles;
        let acc = h.accent.status();
        let ts = h.transcript.status();

        let mut transcript = TranscriptWire {
            state: match ts.state {
                TranscriptState::Off => 0,
                TranscriptState::Loading => 1,
                TranscriptState::Listening => 2,
                TranscriptState::Transcribing => 3,
                TranscriptState::Unavailable => 4,
            },
            enabled: h.transcript.enabled(),
            message: ts.message.clone(),
            rtf: ts.rtf,
            ..Default::default()
        };
        let gen = h.transcript.clear_gen();
        let mut taken = h.transcript.since(tx.sent_lines);
        // A clear: the count went down, or (when many new lines came in since) the clear count moved.
        if taken.0 < tx.sent_lines || gen != tx.clear_gen {
            tx.clear_gen = gen;
            tx.sent_lines = 0;
            // The transcript was cleared (or restarted): tell the window to start over, with everything there is now.
            transcript.reset = true;
            taken = h.transcript.since(0);
        }
        let (total, lines, partial) = taken;
        transcript.new_sides = lines.iter().map(|l| l.side.to_u8()).collect();
        transcript.new_lines = lines.into_iter().map(|l| (l.at_secs, l.text)).collect();
        transcript.partial = partial;
        tx.sent_lines = total;

        let cpu = self.cpu_tenths.load(Ordering::Relaxed);
        Status {
            toggles: h.toggles().iter().map(|t| t.is_on()).collect(),
            presets: h.presets().iter().map(|p| p.load()).collect(),
            level: h.level.load(),
            input_level: h.input_level.load(),
            mic_counters: shared::counters_to_array(&h.counters),
            mic_hands_free: h.counters.hands_free.load(std::sync::atomic::Ordering::Relaxed),
            voice_auto: [h.voice_auto.state.load(Ordering::Relaxed), h.voice_auto.gender.load(Ordering::Relaxed)],
            voice_auto_confirmed: h.voice_auto.confirmed.load(Ordering::Relaxed),
            own_voice_ready: h.voice_auto.own_ready.load(Ordering::Relaxed),
            speaker_counters: shared::counters_to_array(&h.speaker_counters),
            mic_pct: dsp_core::compute_percentiles(h.latency_log.snapshot()).into(),
            speaker_pct: dsp_core::compute_percentiles(h.speaker_latency_log.snapshot()).into(),
            hush_bypassed: h.mic_hush_status.as_ref().is_some_and(|s| s.is_bypassed()),
            bpo_bypassed: h.mic_bpo_v1_status.as_ref().is_some_and(|s| s.is_bypassed()),
            accent: AccentWire {
                voice: acc.voice,
                state: match acc.state {
                    AccentState::Off => 0,
                    AccentState::Loading => 1,
                    AccentState::Starting => 2,
                    AccentState::Active => 3,
                    AccentState::Paused => 4,
                    AccentState::Unavailable => 5,
                },
                rtf: acc.rtf,
                latency_ms: acc.latency_ms,
                underruns: acc.underruns,
                jitter_ms: acc.jitter_ms,
                dropped_input: acc.dropped_input,
                catchups: acc.catchups,
                message: acc.message,
            },
            transcript,
            cpu: (cpu != u32::MAX).then(|| cpu as f32 / 10.0),
            exposure: ipc::ExposureWire {
                dose_pct: h.exposure.dose_pct.load(),
                avg_db: h.exposure.avg_db.load(),
                now_db: h.exposure.now_db.load(),
                shocks: h.exposure.shocks.load(Ordering::Relaxed),
                volume_known: h.exposure.volume_known.load(Ordering::Relaxed),
            },
            recording: self.recording.lock().unwrap().clone().map(|mut r| {
                r.secs = h.recorder.recording_secs().unwrap_or(0);
                r
            }),
            record_signal: self.record_signal.lock().unwrap().clone(),
            server: crate::server_link::live(),
            phone: self.phone.as_ref().map(|p| p.snapshot()).unwrap_or_default(),
        }
    }

    fn apply(self: &Arc<Self>, msg: ClientMsg, writer: &SharedWriter) {
        let h = &self.handles;
        match msg {
            ClientMsg::Toggle { key, on } => {
                if let Some(t) = h.toggles().get(key as usize) {
                    if t.is_on() != on {
                        let name = crate::diag::TOGGLE_NAMES.get(key as usize).copied().unwrap_or("switch");
                        crate::log_info!("[action] {name}: {}", if on { "on" } else { "off" });
                    }
                    t.set(on);
                }
            }
            ClientMsg::Preset { key, val } => {
                if let Some(p) = h.presets().get(key as usize) {
                    let old = p.load();
                    if old != val {
                        let name = crate::diag::PRESET_NAMES.get(key as usize).copied().unwrap_or("setting");
                        crate::log_info!("[action] {name}: {old} -> {val}");
                    }
                    p.store(val);
                }
            }
            ClientMsg::SaveSettings(new) => {
                if let Err(e) = crate::sysutil::set_autostart(new.start_with_windows) {
                    crate::log_error!("[clearspeakrt] {e}");
                }
                if let Err(e) = settings::save(&new) {
                    crate::log_error!("[clearspeakrt] failed to persist settings: {e:#}");
                }
                let mut current = self.settings.lock().unwrap();
                for change in crate::diag::settings_diff(&current, &new) {
                    crate::log_info!("[setting] {change}");
                }
                *current = *new;
            }
            ClientMsg::SetDevice { role: r, id } => {
                crate::log_info!("[action] {}: {}", crate::diag::role_name(r), id.as_deref().unwrap_or("(none / Windows default)"));
                // Opening a device and joining the old worker can take a while: never on the pipe thread.
                queue_device_switch(h.device_switcher.clone(), r, id);
            }
            ClientMsg::RefreshDevices => {
                crate::log_info!("[action] refresh devices");
                let this = self.clone();
                let writer = writer.clone();
                let _ = thread::Builder::new().name("clearspeak-device-refresh".into()).spawn(move || {
                    let list = this.handles.device_switcher.enumerate_devices();
                    let _ = send(&writer, &ServerMsg::Devices(list));
                });
            }
            ClientMsg::AccentVoice(v) => {
                crate::log_info!("[action] accent voice: {}", if v == 0 { "off".to_string() } else { format!("voice {v}") });
                h.accent.set_voice(v)
            }
            ClientMsg::TranscriptEnabled(on) => {
                crate::log_info!("[action] live transcript: {}", if on { "on" } else { "off" });
                h.transcript.set_enabled(on)
            }
            ClientMsg::VoiceAutoRelisten => {
                crate::log_info!("[action] accent voice Auto: listen again");
                h.voice_auto.relisten.store(true, Ordering::Relaxed);
            }
            ClientMsg::SetMyVoice(fp) => {
                crate::log_info!("[action] my voice: use the previewed recording");
                if let Ok(mut slot) = h.voice_auto.new_fingerprint.lock() {
                    *slot = Some(fp);
                }
            }
            ClientMsg::TranscriptClear => {
                crate::log_info!("[action] transcript cleared");
                h.transcript.clear()
            }
            ClientMsg::Quit if !crate::tray::quit_allowed() => {
                crate::log_info!("[action] quit refused: the admin's policy keeps ClearSpeak running");
            }
            ClientMsg::Quit => {
                crate::log_info!("[action] quit");
                self.quit()
            }
            ClientMsg::Phone(c) => {
                crate::log_info!("[phone] {}", crate::phone_host::log_line(&c));
                if let Some(p) = self.phone.as_ref() {
                    p.send(c);
                }
            }
        }
    }

    /// Tells every window to close, then ends the process at once (see `sysutil::terminate_process`).
    fn quit(&self) -> ! {
        crate::log_info!("[clearspeakrt] engine quitting");
        crate::server_link::outbox::add("status", crate::server_link::events::error("engine.stop", "ClearSpeak was closed"));
        // A call being recorded: finish its file so it plays to the end.
        self.handles.recorder.stop_and_wait(Duration::from_secs(2));
        // Phone calls end with a BYE and the account signs out, so the phone server does not keep ringing this PC.
        if let Some(p) = self.phone.as_ref() {
            p.send(sip_phone::Command::SignOut);
            thread::sleep(Duration::from_millis(800));
        }
        for w in self.writers.lock().unwrap().iter() {
            let _ = send(w, &ServerMsg::Shutdown);
        }
        thread::sleep(Duration::from_millis(200));
        crate::sysutil::terminate_process();
    }
}

/// Writes one message with a single write call, so two threads (status ticks and replies) can never interleave
/// half-lines.
fn send(writer: &SharedWriter, msg: &ServerMsg) -> std::io::Result<()> {
    let mut bytes = Vec::new();
    ipc::write_msg(&mut bytes, msg)?;
    let mut w = writer.lock().unwrap();
    w.write_all(&bytes)?;
    w.flush()
}

/// Starts the window (`clearspeak.exe` next to this exe). If it is already open, the new copy just brings the existing
/// window to the front and exits.
fn open_window(mode: ipc::ShowMode) {
    let Ok(me) = std::env::current_exe() else { return };
    let ui = me.with_file_name("clearspeak.exe");
    let arg = match mode {
        ipc::ShowMode::Panel => "--panel",
        ipc::ShowMode::Card => "--card",
        ipc::ShowMode::Full => "--full",
        ipc::ShowMode::Popup => "--popup",
    };
    if let Err(e) = std::process::Command::new(&ui).arg(arg).spawn() {
        crate::log_error!("[clearspeakrt] could not open the window ({}): {e}", ui.display());
    }
}

fn serve(host: Arc<Host>, pipe: File) {
    let Ok(read_half) = pipe.try_clone() else { return };
    let writer: SharedWriter = Arc::new(Mutex::new(pipe));
    if send(&writer, &ServerMsg::Hello(Box::new(host.hello()))).is_err() {
        return;
    }
    host.writers.lock().unwrap().push(writer.clone());
    crate::log_info!("[clearspeakrt] window connected");

    let alive = Arc::new(AtomicBool::new(true));
    {
        let (host, writer, alive) = (host.clone(), writer.clone(), alive.clone());
        let _ = thread::Builder::new().name("clearspeak-status".into()).spawn(move || {
            let mut tx = TxState::default();
            while alive.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(250));
                let st = host.status(&mut tx);
                if send(&writer, &ServerMsg::Status(Box::new(st))).is_err() {
                    break;
                }
            }
            alive.store(false, Ordering::Relaxed);
        });
    }

    let mut reader = PipeReader::new(read_half);
    while alive.load(Ordering::Relaxed) {
        match reader.poll::<ClientMsg>() {
            Polled::Msg(m) => host.apply(m, &writer),
            Polled::Empty => thread::sleep(Duration::from_millis(20)),
            Polled::Closed => break,
        }
    }
    alive.store(false, Ordering::Relaxed);
    host.writers.lock().unwrap().retain(|w| !Arc::ptr_eq(w, &writer));
    crate::log_info!("[clearspeakrt] window disconnected");
}

fn toggle_mute(host: &Host) {
    let m = &host.handles.mic_master_enabled;
    m.set(!m.is_on());
}

/// Low-end PC mode, once a second: feed the governor what the audio paths and the accent report, apply its step.
type SwitchJob = (Arc<dyn crate::shared::LiveDeviceSwitcher>, u8, Option<String>);

/// Device switches run one at a time, in the order they were asked for, on one worker thread. A thread per switch
/// let two quick clicks interleave (ring from one switch, device from the other), leaving the mic or the virtual mic
/// silent until the next switch.
fn queue_device_switch(sw: Arc<dyn crate::shared::LiveDeviceSwitcher>, r: u8, id: Option<String>) {
    static QUEUE: std::sync::OnceLock<Mutex<std::sync::mpsc::Sender<SwitchJob>>> = std::sync::OnceLock::new();
    let tx = QUEUE.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<SwitchJob>();
        let _ = thread::Builder::new().name("clearspeak-device-switch".into()).spawn(move || {
            while let Ok((sw, r, id)) = rx.recv() {
                if matches!(r, role::PHYSICAL_MIC | role::VIRTUAL_SPEAKER_SOURCE) {
                    // A new microphone or call audio source: the warning about the last recording's silent side
                    // was about the old one (the next recording checks again).
                    crate::server_link::update_live(|l| l.recording_problem.clear());
                }
                match r {
                    role::PHYSICAL_MIC => sw.set_physical_mic(id),
                    role::VIRTUAL_MIC_TARGET => sw.set_virtual_mic_target(id),
                    role::VIRTUAL_SPEAKER_SOURCE => sw.set_virtual_speaker_source(id),
                    role::REAL_SPEAKER_OUTPUT => sw.set_real_speaker_output(id),
                    role::MONITOR => sw.set_monitor_device(id),
                    _ => {}
                }
            }
        });
        Mutex::new(tx)
    });
    let _ = tx.lock().unwrap().send((sw, r, id));
}

/// Mic-path frames dropped plus capture gaps so far (a call's dropouts are the difference over the call).
fn dropout_count(h: &EngineHandles) -> u64 {
    h.counters.dropped_frames.load(Ordering::Relaxed) + h.counters.capture_gaps.load(Ordering::Relaxed)
}

/// The `call.quality` event of a call that just ended (nothing without an Admin Server).
fn add_call_quality(h: &EngineHandles, call_id: &str, dropouts_from: u64) {
    if !crate::server_link::outbox::enabled() {
        return;
    }
    let pct = dsp_core::compute_percentiles(h.latency_log.snapshot());
    let acc = h.accent.status();
    let rtf = (acc.voice > 0 && acc.rtf > 0.0).then_some(acc.rtf);
    let dropouts = dropout_count(h).saturating_sub(dropouts_from);
    crate::server_link::outbox::add("call.quality", crate::server_link::events::call_quality(call_id, &pct, dropouts, rtf));
}

/// What the engine knows is broken, for the Admin Server's heartbeat (`None` = nothing). Startup warnings about the
/// virtual microphone count as "no virtual microphone" (the cable / driver is missing or could not be opened).
fn engine_problem(host: &Host) -> Option<String> {
    use accent_onnx::pipeline::AccentState;
    let h = &host.handles;
    if !host.compat.all_ok() {
        return Some("this PC fails the compatibility check".into());
    }
    if h.warnings.iter().any(|w| w.contains("virtual mic")) {
        return Some("no virtual microphone (cable or driver missing)".into());
    }
    if h.accent.voice() > 0 && h.accent.status().state == AccentState::Unavailable {
        return Some("accent could not start".into());
    }
    let bvc_stopped = h.mic_hush_status.as_ref().is_some_and(|s| s.is_bypassed()) || h.mic_bpo_v1_status.as_ref().is_some_and(|s| s.is_bypassed());
    if h.mic_bvc.is_on() && bvc_stopped {
        return Some("background voice removal stopped".into());
    }
    None
}

/// A policy's `default` for the agent's own switches, on the PC's first run under a policy: saved as the agent's
/// choice and switched now when the license allows.
fn apply_policy_defaults(host: &Host, defaults: &[(String, bool)], allowed: crate::license_gate::Allowed) {
    let h = &host.handles;
    let mut s = host.settings.lock().unwrap_or_else(|p| p.into_inner());
    for (feature, on) in defaults {
        let on = *on;
        match feature.as_str() {
            "nc" => {
                s.mic_noise_on = on;
                h.mic_noise.set(on && allowed.nc);
            }
            "bvc" => {
                s.mic_bvc_on = on;
                if !on || allowed.bvc {
                    h.mic_bvc.set(on && allowed.bvc);
                }
            }
            "accent" => {
                s.accent_on = on;
                h.accent.set_voice(if on && allowed.accent { s.accent_voice_index() } else { 0 });
            }
            _ => continue,
        }
        crate::log_info!("[server] policy default: {feature} {}", if on { "on" } else { "off" });
    }
    if let Err(e) = settings::save(&s) {
        crate::log_error!("[server] could not save the policy defaults: {e:#}");
    }
}

/// `last` = each path's processed-frame count a second ago (mic, call audio).
fn perf_second(h: &EngineHandles, g: &mut crate::perf_governor::Governor, last: &mut [u64; 2]) {
    use dsp_core::{classify_status, compute_percentiles, RealtimeStatus};
    const DEADLINE_NS: u64 = (dsp_core::FRAME_SAMPLES as u64 * 1_000_000_000) / dsp_core::SAMPLE_RATE_HZ as u64;
    let change = if h.perf_auto.is_on() {
        // Only a path that processed audio in the last second counts: a stopped path (call audio switched off)
        // keeps its last timings, and they kept saying "overloaded" forever.
        let now = [
            h.counters.frames_processed.load(Ordering::Relaxed),
            h.speaker_counters.frames_processed.load(Ordering::Relaxed),
        ];
        let running = [now[0] > last[0], now[1] > last[1]];
        *last = now;
        let over = |log: &dsp_core::LatencyLog| {
            classify_status(&compute_percentiles(log.snapshot()), DEADLINE_NS, false) == RealtimeStatus::Overloaded
        };
        let accent = h.accent.status();
        g.tick(crate::perf_governor::Signals {
            overloaded: (running[0] && over(&h.latency_log)) || (running[1] && over(&h.speaker_latency_log)),
            // Near its limit, or already paused by it: the RTF can jump past the pause level within a second or two
            // (24 Nov: 0.67 -> 1.36), and counting only "Active" then never paused the extras to make room.
            accent_strained: running[0]
                && matches!(accent.state, accent_onnx::pipeline::AccentState::Active | accent_onnx::pipeline::AccentState::Paused)
                && accent.rtf >= crate::perf_governor::ACCENT_STRAINED_RTF,
        })
    } else {
        g.reset()
    };
    if let Some((old, new, reason)) = change {
        h.perf_step.store(new);
        crate::log_info!(
            "[perf] step {old} -> {new} because {reason}; paused now: {}",
            crate::perf_governor::step_pauses(new)
        );
    }
}

/// The engine side of the listening-exposure meter: restores the shift at start-up, feeds the speaker pipeline the
/// current ear offset (headset rating + Windows volume) once a second, saves every minute and starts a new shift
/// after a long break.
/// Whether the caller's sound went through the speaker path (cleaned and played) since the last time `last` was
/// looked at: its frame count moved, and it is not the call app's own sound copied only for recording.
fn caller_path_running(h: &EngineHandles, last: &std::sync::atomic::AtomicU64) -> bool {
    let frames = h.speaker_counters.frames_processed.load(Ordering::Relaxed);
    let before = last.swap(frames, Ordering::Relaxed);
    before != u64::MAX && before != frames && h.caller_from_app.load(Ordering::Relaxed) == 0
}

/// The speaker side for the heartbeat.
fn speaker_state(host: &Host) -> crate::server_link::heartbeat::SpeakerState {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
    let h = &host.handles;
    let on = caller_path_running(h, &LAST);
    let source = if h.caller_from_app.load(Ordering::Relaxed) != 0 {
        "copied from the call app (recorded only, not cleaned)".to_string()
    } else {
        let s = host.settings.lock().unwrap_or_else(|p| p.into_inner());
        match (&s.virtual_speaker_source_id, s.call_audio_on) {
            (_, false) | (None, _) => String::new(),
            (Some(id), true) if crate::driver_speaker::is_driver_speaker(id) => "ClearSpeak Speaker".to_string(),
            (Some(_), true) => "audio device".to_string(),
        }
    };
    let model = h.speaker_bvc_backend.load();
    crate::server_link::heartbeat::SpeakerState {
        on,
        source,
        nc: h.speaker_noise.is_on(),
        bvc: h.speaker_bvc.is_on() && model != tse_engine::SpeakerBvcBackend::Off.to_index(),
        bvc_model: crate::diag::speaker_bvc_backend_name(model).to_string(),
        studio: h.speaker_studio.is_on(),
        echo: h.echo_cancel.is_on(),
        shock: h.speaker_shock_guard.is_on(),
    }
}

/// Caller-side switches: counted in a call only while the caller's sound really goes through them.
const CALLER_SIDE: [&str; 5] = ["caller noise", "caller voices (BVC)", "caller studio", "loud-sound protection", "echo removal"];

/// Every switch and setting, for the per-call log (`call_log`).
fn call_features(h: &EngineHandles) -> Vec<crate::call_log::Feature> {
    use crate::call_log::Feature;
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
    let caller = caller_path_running(h, &LAST);
    let mut f: Vec<Feature> = h
        .toggles()
        .iter()
        .zip(crate::diag::TOGGLE_NAMES)
        .map(|(t, name)| Feature::switch(name, t.is_on() && (caller || !CALLER_SIDE.contains(&name))))
        .collect();
    f.push(Feature::switch("caller audio", caller));
    f.extend(h.presets().iter().zip(crate::diag::PRESET_NAMES).map(|(p, name)| Feature::value(name, p.load().to_string())));
    let voice = h.accent.voice();
    f.push(Feature::switch("accent", voice > 0));
    let voice_name = match voice {
        0 => "off",
        v => accent_onnx::VOICE_NAMES.get(v as usize - 1).copied().unwrap_or("?"),
    };
    f.push(Feature::value("accent voice", voice_name));
    f.push(Feature::value("accent state", format!("{:?}", h.accent.status().state)));
    f.push(Feature::switch("transcript", h.transcript.enabled()));
    f.push(Feature::switch("Bluetooth call mode", h.counters.hands_free.load(Ordering::Relaxed)));
    f.push(Feature::value("microphone", h.counters.capture_device.lock().map(|d| d.clone()).unwrap_or_default()));
    f
}

/// Figures printed only at the start and the end of a call.
fn call_stats(h: &EngineHandles) -> String {
    format!(
        "listening exposure today {:.0}%, {} loud sound(s) blocked today",
        h.exposure.dose_pct.load(),
        h.exposure.shocks.load(Ordering::Relaxed)
    )
}

struct ExposureTick {
    last_volume: Option<audio_io::volume::OutputVolume>,
}

impl ExposureTick {
    fn start(h: &EngineHandles) -> Self {
        use crate::exposure_store as store;
        let saved = store::carry_over(store::load(), store::now_secs());
        let ex = &h.exposure;
        ex.shocks.store(saved.shocks, Ordering::Relaxed);
        ex.last_heard.store(saved.last_heard, Ordering::Relaxed);
        ex.dose_pct.store((saved.dose * 100.0) as f32);
        ex.avg_db.store(saved.totals().avg_db() as f32);
        *ex.totals.lock().unwrap() = saved.totals();
        *ex.replace.lock().unwrap() = Some(saved.totals());
        crate::log_info!(
            "[exposure] shift so far: {:.0}% of the daily limit, {:.0} min of call audio, {} loud sounds blocked",
            saved.dose * 100.0,
            saved.listen_secs / 60.0,
            saved.shocks
        );
        Self { last_volume: None }
    }

    fn second(&mut self, h: &EngineHandles, settings: &Settings, save_now: bool) {
        use crate::exposure_store as store;
        let ex = &h.exposure;
        let volume = audio_io::volume::output_volume(settings.real_speaker_output_device_id.as_deref());
        let key = |v: Option<audio_io::volume::OutputVolume>| v.map(|v| (v.db.round() as i32, v.muted));
        if key(volume) != key(self.last_volume) {
            match volume {
                Some(v) => crate::log_info!(
                    "[exposure] output volume {:.0} dB{}",
                    v.db,
                    if v.muted { " (muted)" } else { "" }
                ),
                None => crate::log_info!("[exposure] output volume unknown; assuming full volume"),
            }
        }
        self.last_volume = volume;
        ex.volume_known.store(volume.is_some(), Ordering::Relaxed);
        ex.ear_offset_db.store(store::ear_offset(settings.headset_db_spl, volume).unwrap_or(f32::NAN));

        let now = store::now_secs();
        let last_heard = ex.last_heard.load(Ordering::Relaxed);
        if last_heard > 0 && store::is_new_shift(last_heard, now) {
            crate::log_info!("[exposure] {} h with no call audio: starting a new shift", store::BREAK_RESET_SECS / 3600);
            // The shift that just ended, for the Admin Server (nothing without one).
            let t = *ex.totals.lock().unwrap();
            crate::server_link::outbox::add(
                "exposure",
                crate::server_link::events::exposure(ex.dose_pct.load(), t.listen_secs, ex.shocks.load(Ordering::Relaxed)),
            );
            *ex.replace.lock().unwrap() = Some(dsp_core::ExposureTotals::default());
            ex.shocks.store(0, Ordering::Relaxed);
            ex.last_heard.store(0, Ordering::Relaxed);
            ex.dose_pct.store(0.0);
            ex.avg_db.store(0.0);
            store::save(&store::Saved::default());
            return;
        }
        if save_now && last_heard > 0 {
            let t = *ex.totals.lock().unwrap();
            store::save(&store::Saved {
                dose: t.dose,
                listen_secs: t.listen_secs,
                energy: t.energy,
                shocks: ex.shocks.load(Ordering::Relaxed),
                last_heard,
            });
        }
    }
}

/// Entry point of `clearspeak-engine.exe`. Never returns.
/// The engine runs above normal priority. The accent's own thread was already raised, but the ONNX Runtime threads
/// doing the model work are created by ORT at the process's priority: when another app pushed the PC to 100% they
/// got an equal share with it, the accent's RTF jumped from ~0.65 to ~1.4 and it paused (log, 24 Nov). Everything is
/// raised one class, so the threads that lower themselves (transcript, voice detection re-checks) still sit below
/// the audio and accent work.
pub fn raise_process_priority() {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentProcess() -> isize;
            fn SetPriorityClass(h: isize, class: u32) -> i32;
        }
        const ABOVE_NORMAL_PRIORITY_CLASS: u32 = 0x0000_8000;
        if unsafe { SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS) } != 0 {
            crate::log_info!("[clearspeakrt] engine priority: above normal");
        } else {
            crate::log_error!("[clearspeakrt] could not raise the engine priority: {}", std::io::Error::last_os_error());
        }
    }
}

/// Started by Windows at sign-in: load nothing until the PC has settled (see `sysutil::CalmWait`), so ClearSpeak does
/// not add its model loading to the sign-in rush. Opening the ClearSpeak window ends the wait at once.
fn wait_for_calm_pc() {
    #[cfg(windows)]
    {
        let start_now = crate::sysutil::StartNow::create();
        let mut wait = crate::sysutil::CalmWait::default();
        let mut prev = crate::sysutil::system_cpu_times_100ns();
        crate::log_info!("[startup] started at sign-in: waiting for the PC to settle before loading");
        loop {
            let asked = match &start_now {
                Some(ev) => ev.wait(1000),
                None => {
                    thread::sleep(Duration::from_secs(1));
                    false
                }
            };
            if asked {
                crate::log_info!("[startup] window opened: starting now ({} s after sign-in)", wait.elapsed());
                return;
            }
            let now = crate::sysutil::system_cpu_times_100ns();
            let pc = match (prev, now) {
                (Some(a), Some(b)) => crate::sysutil::system_cpu_percent(a, b),
                _ => None,
            };
            prev = now;
            if wait.second(pc) {
                crate::log_info!(
                    "[startup] PC settled: starting {} s after sign-in (all apps {})",
                    wait.elapsed(),
                    pc.map_or("unknown".to_string(), |p| format!("{p:.0}%"))
                );
                return;
            }
        }
    }
}

pub fn run_engine() {
    if another_instance_running("Local\\ClearSpeak-engine") {
        return;
    }
    // Must happen before anything that touches WASAPI on this thread (see `audio_io::initialize_com_for_this_thread`).
    audio_io::initialize_com_for_this_thread();
    crate::logging::init(&setup::app_data_dir());
    // Names this agent's log folder on the share (`<license name>_<PC>`) before the first line is written.
    crate::logging::set_person(
        crate::license_gate::holder_name(&crate::dpapi::unprotect(&settings::load().license_key)).as_deref(),
    );
    crate::crash::install(&setup::app_data_dir(), "clearspeak.log");
    // audio-io reports everything through one channel; route its informational notes to INFO so the log's ERROR
    // lines are real errors only.
    audio_io::set_error_sink(|msg| match msg.split_once("] INFO: ") {
        Some((_, note)) => crate::log_info!("[audio-io] {note}"),
        None => crate::log_error!("{msg}"),
    });
    if std::env::args().any(|a| a == crate::sysutil::AT_SIGN_IN_ARG) {
        wait_for_calm_pc();
    }
    crate::log_info!("[clearspeakrt] engine starting");
    raise_process_priority();
    if let Some(note) = setup::take_migration_note() {
        crate::log_info!("{note}");
    }

    let saved = settings::load();
    let booted = bootstrap(&saved);
    crate::diag::log_session_header(&booted.settings, &booted.devices);
    if let Err(e) = crate::sysutil::set_autostart(booted.settings.start_with_windows) {
        crate::log_error!("[clearspeakrt] {e}");
    }
    crate::sysutil::start_mute_hotkey();
    crate::tray::start();

    let host = Arc::new(Host {
        handles: booted.handles,
        settings: Mutex::new(booted.settings),
        devices: booted.devices,
        compat: booted.compat,
        bvc_extraction_error: booted.bvc_extraction_error,
        writers: Mutex::new(Vec::new()),
        cpu_tenths: AtomicU32::new(u32::MAX),
        recording: Mutex::new(None),
        record_signal: Mutex::new(String::new()),
        phone: crate::phone_host::start(),
    });

    // The built-in phone: saved account, callers through the call audio path, colleagues' status, the incoming-call
    // pop-up, accent on for calls.
    if let Some(phone) = host.phone.clone() {
        let (h2, h3) = (host.clone(), host.clone());
        crate::phone_host::spawn_worker(
            phone,
            host.handles.clone(),
            move || h2.settings.lock().unwrap_or_else(|p| p.into_inner()).clone(),
            move || !h3.writers.lock().unwrap_or_else(|p| p.into_inner()).is_empty(),
            || open_window(ipc::ShowMode::Popup),
        );
    }

    // Accent voice "Auto": male / female detection picks the matching voice (see `voice_auto`).
    {
        let host = host.clone();
        let handles = host.handles.clone();
        let _ = thread::Builder::new()
            .name("clearspeak-voice-auto".into())
            .spawn(move || crate::voice_auto::run(handles, move || host.settings.lock().unwrap_or_else(|p| p.into_inner()).clone()));
    }

    // License gate: every few seconds, switch off the features this PC's license does not allow (nothing without a working license).
    {
        let host = host.clone();
        crate::device_id::start_reading();
        // Activated PCs check in with the license server (fresh token, revocation, admin's message).
        crate::online_license::spawn_checkin_thread();
        // An Admin Server (agent.json or a saved address): enrolment, policy, events... Nothing without one.
        {
            let host = host.clone();
            crate::server_link::listen::set_tap(host.handles.recorder.clone());
            let h2 = host.clone();
            crate::server_link::set_sign_out(Box::new(move || {
                // As the window's Sign out: the license and the person's name go (the Device Code stays).
                let mut s = h2.settings.lock().unwrap_or_else(|p| p.into_inner());
                s.license_key.clear();
                s.user_name.clear();
                s.user_email.clear();
                if let Err(e) = settings::save(&s) {
                    crate::log_error!("[server] could not save the signed-out settings: {e:#}");
                }
            }));
            crate::server_link::link::spawn(Box::new(move || {
                let h = &host.handles;
                let voice = h.accent.voice();
                let speaker = speaker_state(&host);
                crate::server_link::heartbeat::EngineState {
                    problem: engine_problem(&host),
                    mic_on: h.mic_master_enabled.is_on(),
                    mic_frames: h.counters.frames_processed.load(Ordering::Relaxed),
                    lowend_step: h.perf_step.load(),
                    in_call: crate::server_link::listen::in_call(),
                    call_app: crate::server_link::heartbeat::call_app(),
                    nc: h.mic_noise.is_on(),
                    bvc: h.mic_bvc.is_on(),
                    accent: voice > 0,
                    accent_voice: if voice == 0 { String::new() } else { accent_onnx::VOICE_NAMES.get(voice as usize - 1).copied().unwrap_or("").to_string() },
                    speaker,
                }
            }));
        }
        crate::server_link::link::engine_started(&setup::app_data_dir(), &host.devices);
        let _ = thread::Builder::new().name("clearspeak-license-gate".into()).spawn(move || {
            let mut last_logged = String::new();
            // What the license allowed at the previous check; a feature allowed again is restored from the settings.
            let mut before: Option<crate::license_gate::Allowed> = None;
            // The transcript lock at the previous check (to give the agent's own switch back when it is lifted).
            let mut transcript_lock = crate::license_gate::Mode::Agent;
            // The speaker-side locks seen last pass (a lock lifted goes back to the agent's switches), and when the admin's
            // keep-days cleanup last ran.
            let mut prev_rules = crate::license_gate::Rules::default();
            let mut cleaned: Option<std::time::Instant> = None;
            let mut policy_seen = crate::server_link::policy::generation();
            loop {
                // Every 5 s, and at once (within a second) when a new policy arrives from the Admin Server.
                for _ in 0..5 {
                    thread::sleep(Duration::from_secs(1));
                    if crate::server_link::policy::generation() != policy_seen {
                        break;
                    }
                }
                policy_seen = crate::server_link::policy::generation();
                let devices = crate::device_id::texts();
                if devices.is_empty() {
                    continue; // still reading this PC's identity
                }
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                let settings = host.settings.lock().unwrap().clone();
                let status = crate::license_gate::status_for(&settings, &devices, now, crate::clock_guard::registry_mark());
                // Signed in or out: the log moves to that agent's folder on the share.
                crate::logging::set_person(
                    crate::license_gate::holder_name(&crate::dpapi::unprotect(&settings.license_key)).as_deref(),
                );
                // Logged once per change (never the token, name or email): explains "why did noise removal switch off".
                let line = crate::diag::license_line(&status, now);
                if line != last_logged {
                    crate::log_info!("[license] {line}");
                    last_logged = line;
                }
                let licensed = crate::license_gate::allowed(&status);
                // The Admin Server's policy (if any) narrows what the license allows and may lock features on.
                let rules = crate::server_link::rules_now();
                let allowed = rules.narrow(licensed);
                crate::license_gate::enforce(&host.handles, allowed);
                if let Some(prev) = before {
                    crate::license_gate::restore(&host.handles, prev, allowed, &settings);
                }
                crate::license_gate::force_on(&host.handles, rules.forced(licensed), &settings);
                // The live transcript, when the Admin Server locks it on or off.
                {
                    use crate::license_gate::Mode;
                    let t = &host.handles.transcript;
                    match rules.transcript {
                        Mode::On if !t.enabled() => t.set_enabled(true),
                        Mode::Off if t.enabled() => t.set_enabled(false),
                        // Lock lifted: back to the agent's own switch (a recorded call keeps its transcript running).
                        Mode::Agent if transcript_lock != Mode::Agent => {
                            if settings.transcript_on {
                                t.set_enabled(true);
                            } else if host.recording.lock().unwrap().is_none() {
                                t.set_enabled(false);
                            }
                        }
                        _ => {}
                    }
                    if rules.transcript != transcript_lock {
                        crate::log_info!("[server] live transcript: {:?} by the admin's rules", rules.transcript);
                        transcript_lock = rules.transcript;
                    }
                }
                // The speaker (call audio) side, when the Admin Server locks its switches.
                crate::license_gate::apply_speaker_locks(&host.handles, &rules, &prev_rules, allowed, &settings);
                if rules.call_audio != prev_rules.call_audio {
                    let on = crate::license_gate::locked_or(rules.call_audio, settings.call_audio_on);
                    crate::log_info!("[server] call audio: {:?} by the admin's rules ({})", rules.call_audio, if on { "on" } else { "off" });
                    // Starting or stopping the speaker path can take a moment: never on this thread.
                    let source = if on { settings.virtual_speaker_source_id.clone() } else { None };
                    let switcher = host.handles.device_switcher.clone();
                    let _ = thread::Builder::new().name("clearspeak-call-audio-lock".into()).spawn(move || switcher.set_virtual_speaker_source(source));
                }
                prev_rules = rules;
                // The admin's keep-days for recordings and transcripts on this PC: checked every hour.
                let admin_days = crate::server_link::live().keep_days;
                if admin_days > 0 && cleaned.is_none_or(|t| t.elapsed() >= Duration::from_secs(3600)) {
                    cleaned = Some(std::time::Instant::now());
                    let dir = crate::setup::app_data_dir().join("transcripts");
                    let gone = crate::transcript_files::delete_older_than(&dir, admin_days, std::time::SystemTime::now());
                    if gone > 0 {
                        crate::log_info!("[transcript] deleted {gone} saved call file(s) older than {admin_days} days (the admin's rule)");
                    }
                }
                // The first policy on this PC: its defaults for the agent's own switches (once).
                if let Some(defaults) = crate::server_link::policy::take_first_defaults() {
                    apply_policy_defaults(&host, &defaults, allowed);
                }
                before = Some(allowed);
            }
        });
    }

    // Tray menu, tray icon clicks and the Ctrl+Shift+M hotkey. They only touch the engine's own switches, so they work
    // with no window open.
    {
        let host = host.clone();
        let _ = thread::Builder::new().name("clearspeak-engine-ui-events".into()).spawn(move || {
            let mut cpu = crate::sysutil::CpuSampler::new();
            let mut ticks = 0u32;
            let mut exposure = ExposureTick::start(&host.handles);
            let mut governor = crate::perf_governor::Governor::new();
            let mut perf_frames = [0u64; 2];
            let mut sys_cpu_prev = crate::sysutil::system_cpu_times_100ns();
            let mut calls = crate::call_log::CallTracker::default();
            let mut auto_record = AutoRecord::default();
            let mut watch = crate::diag::StateWatch::default();
            let (mut cpu_sum, mut cpu_max, mut cpu_n) = (0.0f32, 0.0f32, 0u32);
            let (mut perf_sum, mut perf_n) = (0.0f32, 0u32);
            let mut quality_from: Option<u64> = None;
            loop {
                thread::sleep(Duration::from_millis(100));
                for action in crate::tray::take_actions() {
                    match action {
                        crate::tray::TrayAction::Open => open_window(ipc::ShowMode::Panel),
                        crate::tray::TrayAction::OpenFull => open_window(ipc::ShowMode::Full),
                        crate::tray::TrayAction::ToggleMute => toggle_mute(&host),
                        crate::tray::TrayAction::Quit if !crate::tray::quit_allowed() => {
                            crate::log_info!("[action] quit refused: the admin's policy keeps ClearSpeak running");
                        }
                        crate::tray::TrayAction::Quit => {
                            for line in calls.end(&call_stats(&host.handles)) {
                                crate::log_info!("{line}");
                            }
                            for s in calls.take_summaries() {
                                crate::server_link::outbox::add("call.summary", crate::server_link::events::call_summary(&s));
                            }
                            host.quit()
                        }
                    }
                }
                if crate::sysutil::take_hotkey_pressed() {
                    toggle_mute(&host);
                }
                ticks += 1;
                if ticks % 5 == 0 {
                    watch.check(&host.handles);
                }
                if ticks % 10 == 0 {
                    let settings = host.settings.lock().unwrap().clone();
                    exposure.second(&host.handles, &settings, ticks % 600 == 0);
                    perf_second(&host.handles, &mut governor, &mut perf_frames);
                    let apps = crate::call_log::mic_users();
                    // One customer call at a time, from VICIdial, or the line plus someone speaking (`call_log`),
                    // whether or not recording is on: its summary is the call's talk time.
                    let (vstate, softphone_only) = auto_record.call_signals(&host, &settings);
                    calls.offer_id(auto_record.unclaimed_id());
                    let signals = crate::call_log::Signals {
                        apps: &apps,
                        softphone_only,
                        vicidial: vstate.as_ref(),
                        voice: host.handles.recorder.take_voice(),
                    };
                    for line in calls.tick(&signals, call_features(&host.handles), &call_stats(&host.handles)) {
                        crate::log_info!("{line}");
                    }
                    auto_record.note_call(calls.call_id());
                    // Dropped frames and capture gaps at the start of the call, for its `call.quality` event.
                    if calls.in_call() && quality_from.is_none() {
                        quality_from = Some(dropout_count(&host.handles));
                    }
                    for s in calls.take_summaries() {
                        let from = quality_from.take().unwrap_or_else(|| dropout_count(&host.handles));
                        crate::server_link::outbox::add("call.summary", crate::server_link::events::call_summary(&s));
                        add_call_quality(&host.handles, &s.call_id, from);
                    }
                    if calls.in_call() && quality_from.is_none() {
                        quality_from = Some(dropout_count(&host.handles)); // a new call started in the same second
                    }
                    // For the Admin Server's heartbeat and live listen (cheap stores; nothing reads them without one).
                    crate::server_link::listen::set_in_call(calls.in_call());
                    crate::server_link::listen::set_line_open(calls.line(false).open());
                    crate::server_link::heartbeat::set_call_app(calls.call_app().unwrap_or(""));
                    auto_record.second(&host, &mut calls, &apps, vstate);
                }
                if ticks % 10 == 0 {
                    if let Some(p) = cpu.sample() {
                        host.cpu_tenths.store((p * 10.0) as u32, Ordering::Relaxed);
                        cpu_sum += p;
                        cpu_max = cpu_max.max(p);
                        cpu_n += 1;
                        perf_sum += p;
                        perf_n += 1;
                    }
                }
                // Every 5 minutes: the engine's average CPU and CPU-saving step, for the Admin Server.
                if ticks % 3000 == 0 && perf_n > 0 {
                    let step = host.handles.perf_step.load();
                    crate::server_link::outbox::add("perf", crate::server_link::events::perf(perf_sum / perf_n as f32, None, step));
                    (perf_sum, perf_n) = (0.0, 0);
                }
                // Every hour: the listening exposure so far this shift.
                if ticks % 36_000 == 0 {
                    let ex = &host.handles.exposure;
                    let t = *ex.totals.lock().unwrap();
                    crate::server_link::outbox::add(
                        "exposure",
                        crate::server_link::events::exposure(ex.dose_pct.load(), t.listen_secs, ex.shocks.load(Ordering::Relaxed)),
                    );
                }
                if ticks % 600 == 0 && cpu_n > 0 {
                    // The whole PC too, and the power state: an accent that slows down while the engine itself is
                    // quiet means other apps, or Windows power saving, took the CPU.
                    let sys_now = crate::sysutil::system_cpu_times_100ns();
                    let pc = match (sys_cpu_prev, sys_now) {
                        (Some(a), Some(b)) => crate::sysutil::system_cpu_percent(a, b),
                        _ => None,
                    };
                    sys_cpu_prev = sys_now;
                    crate::log_info!(
                        "[health] engine CPU last 60s: avg {:.1}% / worst {:.1}% of the whole PC; all apps {}; {}",
                        cpu_sum / cpu_n as f32,
                        cpu_max,
                        pc.map_or("unknown".to_string(), |p| format!("{p:.0}%")),
                        crate::sysutil::power_line(),
                    );
                    (cpu_sum, cpu_max, cpu_n) = (0.0, 0.0, 0);
                }
            }
        });
    }

    // Started by hand or by the installer (no --background): show the card once. Autostart at sign-in passes
    // --background and stays in the tray.
    if !std::env::args().any(|a| a == "--background") {
        open_window(ipc::ShowMode::Card);
    }

    loop {
        match ipc::accept() {
            Ok(pipe) => {
                let host = host.clone();
                let _ = thread::Builder::new().name("clearspeak-client".into()).spawn(move || serve(host, pipe));
            }
            Err(e) => {
                crate::log_error!("[clearspeakrt] pipe accept failed: {e}");
                thread::sleep(Duration::from_secs(1));
            }
        }
    }
}
