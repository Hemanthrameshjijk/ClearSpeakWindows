//! The built-in phone inside the engine (`clearspeak-engine.exe`), so calls go on with the window closed.
//!
//! - Starts `sip_phone::Phone` (recordings into the same folder as the automatic call recordings).
//! - Signs the saved account in at start, when the agent's last Sign in worked.
//! - While a call is live, the callers go through ClearSpeak's call audio path (cleaned, transcribed, recorded, echo
//!   reference, played on the chosen headset); only if that path is not available does it play them itself.
//! - Watches the status of the colleagues in the contacts (busy lamp field).
//! - A call that rings with no window open opens the window as the incoming-call pop-up (when allowed).
//! - "Convert my accent on phone calls": switches accent on when a call connects (if the license and the admin allow
//!   it) and back off when the last call ends, unless the agent had it on already.
//!
//! The microphone needs nothing here: the engine's mic pipeline calls `sip_phone::feed_mic` with its final frame.

use crate::settings::Settings;
use crate::shared::EngineHandles;
use sip_phone::{Command, Phone};
use std::sync::Arc;
use std::time::Duration;

pub fn start() -> Option<Arc<Phone>> {
    let dir = crate::setup::app_data_dir().join("transcripts");
    match Phone::start(dir) {
        Ok(p) => {
            crate::log_info!("[phone] built-in phone ready");
            Some(Arc::new(p))
        }
        Err(e) => {
            crate::log_error!("[phone] could not start the built-in phone: {e}");
            None
        }
    }
}

/// The saved account with its password decrypted, ready for `Command::SignIn`.
pub fn account_from(s: &Settings) -> sip_phone::Account {
    let mut a = s.phone_account.clone();
    a.password = crate::dpapi::unprotect(&s.phone_password);
    a
}

/// What a command looks like in the log: never the password, the server or a number dialled.
pub fn log_line(c: &Command) -> String {
    match c {
        Command::SignIn(a) => format!("sign in ({:?})", a.transport),
        Command::Dial { line, .. } => format!("call on line {}", line + 1),
        Command::Transfer { line, .. } => format!("transfer line {}", line + 1),
        Command::Consult { line, .. } => format!("talk first about line {}", line + 1),
        Command::Watch(list) => format!("watch {} colleague(s)", list.len()),
        Command::Dtmf { line, .. } => format!("keypad tone on line {}", line + 1),
        other => format!("{other:?}"),
    }
}

fn accent_allowed(s: &Settings) -> bool {
    let devices = crate::device_id::texts();
    if devices.is_empty() {
        return false;
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let status = crate::license_gate::status_for(s, &devices, now, crate::clock_guard::registry_mark());
    crate::server_link::rules_now().narrow(crate::license_gate::allowed(&status)).accent
}

/// The extensions to watch: every contact whose number is a short extension (not an outside number).
pub fn watch_list(s: &Settings) -> Vec<String> {
    s.phone_contacts
        .iter()
        .map(|c| c.number.trim().to_string())
        .filter(|n| !n.is_empty() && n.len() <= 6 && n.chars().all(|c| c.is_ascii_digit()))
        .collect()
}

/// Runs for the life of the engine. `window_open`: a window is connected to the engine now; `open_popup` opens one
/// as the incoming-call pop-up.
pub fn spawn_worker(
    phone: Arc<Phone>,
    handles: EngineHandles,
    settings: impl Fn() -> Settings + Send + 'static,
    window_open: impl Fn() -> bool + Send + 'static,
    open_popup: impl Fn() + Send + 'static,
) {
    let _ = std::thread::Builder::new().name("clearspeak-phone".into()).spawn(move || {
        audio_io::initialize_com_for_this_thread();
        let s = settings();
        if s.phone_auto_sign_in && !s.phone_account.user.trim().is_empty() {
            crate::log_info!("[phone] signing in the saved account");
            phone.send(Command::SignIn(account_from(&s)));
        }
        let mut watching: Vec<String> = Vec::new();
        let mut render: Option<audio_io::render::HardwareRender> = None;
        let mut through_path = false;
        let mut accent_by_phone = false;
        let mut was_talking = false;
        let mut was_ringing = false;
        let mut tick = 0u32;
        loop {
            std::thread::sleep(Duration::from_millis(100));
            tick = tick.wrapping_add(1);

            // Colleagues to watch follow the contacts (checked once a second).
            if tick % 10 == 0 {
                let list = watch_list(&settings());
                if list != watching {
                    watching = list.clone();
                    phone.send(Command::Watch(list));
                }
            }

            // Callers to the speaker while a call is live: through the call audio path, else played directly.
            let want = phone.wants_speaker();
            if want && render.is_none() && !through_path {
                let (p, c) = dsp_core::make_ring_buffer(0.5);
                if handles.device_switcher.set_phone_caller(Some(c)) {
                    phone.set_speaker(Some(p));
                    through_path = true;
                } else {
                    let (p, c) = dsp_core::make_ring_buffer(0.5);
                    let counters = Arc::new(dsp_core::FrameCounters::default());
                    let out = settings().real_speaker_output_device_id;
                    let started = match out.as_deref() {
                        Some(id) => audio_io::render::HardwareRender::start_on_device_id_or_default(id, c, counters),
                        None => audio_io::render::HardwareRender::start_default(c, counters),
                    };
                    match started {
                        Ok(r) => {
                            phone.set_speaker(Some(p));
                            render = Some(r);
                            crate::log_info!("[phone] call audio playing directly on {}", if out.is_some() { "the chosen speaker" } else { "the Windows default speaker" });
                        }
                        Err(e) => crate::log_error!("[phone] cannot play the call: {e:#}"),
                    }
                }
            } else if !want {
                if through_path {
                    phone.set_speaker(None);
                    handles.device_switcher.set_phone_caller(None);
                    through_path = false;
                }
                if let Some(r) = render.take() {
                    phone.set_speaker(None);
                    r.stop();
                }
            }

            // A call rings with no window open: the pop-up.
            let ringing = phone.snapshot().ringing_line().is_some();
            if ringing && !was_ringing && settings().phone_popup && !window_open() {
                crate::log_info!("[phone] incoming call: opening the pop-up");
                open_popup();
            }
            was_ringing = ringing;

            // Accent on for calls.
            let snap = phone.snapshot();
            let talking = snap.talking();
            // When a call connects, and every half second during it (the agent can switch it on or off mid-call).
            if talking && (!was_talking || tick % 5 == 0) {
                let s = settings();
                if s.phone_accent_on_calls && handles.accent.voice() == 0 && accent_allowed(&s) {
                    let mut on = s.clone();
                    on.accent_on = true;
                    let v = crate::ui_logic::accent_voice_now(&on, handles.voice_auto.gender()).max(1);
                    handles.accent.set_voice(v);
                    accent_by_phone = true;
                    crate::log_info!("[phone] accent on for the call");
                } else if accent_by_phone && !s.phone_accent_on_calls && !s.accent_on {
                    handles.accent.set_voice(0);
                    accent_by_phone = false;
                    crate::log_info!("[phone] accent switched off during the call");
                }
            }
            was_talking = talking;
            if accent_by_phone && !snap.any_call() {
                accent_by_phone = false;
                if !settings().accent_on {
                    handles.accent.set_voice(0);
                    crate::log_info!("[phone] accent back off after the call");
                }
            }
        }
    });
}
