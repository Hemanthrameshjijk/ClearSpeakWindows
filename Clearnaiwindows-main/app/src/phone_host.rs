//! The built-in phone inside the engine (`clearspeak-engine.exe`), so calls go on with the window closed.
//!
//! - Starts `sip_phone::Phone` (recordings into the same folder as the automatic call recordings).
//! - Signs the saved account in at start, when the agent's last Sign in worked.
//! - Plays the callers on the speaker / headset chosen for ClearSpeak (the real output device) while a call is live.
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

/// Runs for the life of the engine.
pub fn spawn_worker(phone: Arc<Phone>, handles: EngineHandles, settings: impl Fn() -> Settings + Send + 'static) {
    let _ = std::thread::Builder::new().name("clearspeak-phone".into()).spawn(move || {
        audio_io::initialize_com_for_this_thread();
        let s = settings();
        if s.phone_auto_sign_in && !s.phone_account.user.trim().is_empty() {
            crate::log_info!("[phone] signing in the saved account");
            phone.send(Command::SignIn(account_from(&s)));
        }
        let mut render: Option<audio_io::render::HardwareRender> = None;
        let mut accent_by_phone = false;
        let mut was_talking = false;
        loop {
            std::thread::sleep(Duration::from_millis(100));

            // Callers to the speaker while a call is live.
            let want = phone.wants_speaker();
            if want && render.is_none() {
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
                        crate::log_info!("[phone] call audio playing on {}", if out.is_some() { "the chosen speaker" } else { "the Windows default speaker" });
                    }
                    Err(e) => crate::log_error!("[phone] cannot play the call: {e:#}"),
                }
            } else if !want {
                if let Some(r) = render.take() {
                    phone.set_speaker(None);
                    r.stop();
                }
            }

            // Accent on for calls.
            let snap = phone.snapshot();
            let talking = snap.talking();
            if talking && !was_talking {
                let s = settings();
                if s.phone_accent_on_calls && handles.accent.voice() == 0 && accent_allowed(&s) {
                    let mut on = s.clone();
                    on.accent_on = true;
                    let v = crate::ui_logic::accent_voice_now(&on, handles.voice_auto.gender()).max(1);
                    handles.accent.set_voice(v);
                    accent_by_phone = true;
                    crate::log_info!("[phone] accent on for the call");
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
