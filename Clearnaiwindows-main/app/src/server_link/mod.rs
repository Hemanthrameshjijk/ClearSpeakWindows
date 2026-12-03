//! The link to the customer's own Admin Server ("Agent API v2", the server repo's `docs/agent-api-v2.md`): enrolment,
//! the admin's policy, events, logs, live status and commands, recordings, transcripts, live listen and updates.
//!
//! All of it is additive. A PC with no server address (no `%ProgramData%\ClearSpeak\agent.json`, nothing saved at
//! activation, no `CLEARSPEAK_LICENSE_URL`) never starts any of this and behaves exactly as before.
//!
//! * [`agent`]: `agent.json`, written by the installer (the app only reads it).
//! * [`sign`] and [`client`]: the signed requests every v2 call except enrolment uses.
//! * [`enrol`]: a PC set up with an enrolment token gets its license by itself.
//! * [`policy`]: the admin's signed policy (features off / locked on, upload settings), enforced in `license_gate`.
//! * [`outbox`] and [`events`]: events stored locally and uploaded in batches.
//! * [`logs`]: yesterday's log once a day (instead of the log shares when the policy says so).
//! * [`heartbeat`]: live status every few seconds (the server sets the pace) and the admin's commands.
//! * [`recordings`] and [`transcripts`]: a call's WAV and masked transcript after the call.
//! * [`listen`]: live listen for a supervisor.
//! * [`update`]: a newer release, downloaded and checked, offered with "Update now".
//! * [`link`]: starts it all in the engine.
//!
//! Network work runs on its own threads in the engine process; audio threads never wait on it.

pub mod agent;
pub mod client;
pub mod conn;
pub mod enrol;
pub mod events;
pub mod heartbeat;
pub mod link;
pub mod listen;
pub mod logs;
pub mod outbox;
pub mod policy;
pub mod recordings;
pub mod sign;
pub mod transcripts;
pub mod update;

use std::path::PathBuf;
use std::sync::Mutex;

/// What the window shows about the Admin Server, sent with every status (`ipc::Status::server`).
static LIVE: Mutex<Option<crate::ipc::ServerWire>> = Mutex::new(None);

/// The engine's current [`crate::ipc::ServerWire`] (all defaults without a server).
pub fn live() -> crate::ipc::ServerWire {
    LIVE.lock().map(|l| l.clone().unwrap_or_default()).unwrap_or_default()
}

pub(crate) fn update_live(f: impl FnOnce(&mut crate::ipc::ServerWire)) {
    if let Ok(mut l) = LIVE.lock() {
        f(l.get_or_insert_with(Default::default));
    }
}

/// Shows a message from the admin in the window (the last few are kept; each has a number so it shows once).
pub fn show_message(text: &str) {
    update_live(|l| {
        let n = l.messages.last().map_or(1, |(n, _)| n + 1);
        l.messages.push((n, text.to_string()));
        let over = l.messages.len().saturating_sub(5);
        l.messages.drain(..over);
    });
}

/// What the engine does for a `sign_out` command (set once by the engine, see [`set_sign_out`]).
static SIGN_OUT: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> = std::sync::OnceLock::new();

pub fn set_sign_out(f: Box<dyn Fn() + Send + Sync>) {
    let _ = SIGN_OUT.set(f);
}

/// Forgets this PC's license as the window's Sign out does, and tells an open window to sign out too.
pub fn sign_out() {
    crate::online_license::forget();
    if let Some(f) = SIGN_OUT.get() {
        f();
    }
    update_live(|l| l.sign_out_gen += 1);
}

/// Sends what waits on this PC right now (events, finished recordings and transcripts, today's and yesterday's
/// logs), best effort: before a sign-out, so nothing already recorded is stranded on the PC.
pub fn flush(client: &client::Client) {
    if let Err(e) = outbox::flush(client) {
        crate::log_info!("[server] events not all sent before stopping ({e})");
    }
    recordings::flush(client);
    let _ = logs::collect(client, &crate::setup::app_data_dir());
}

/// The admin switched this PC, its person, license or organisation off: send what waits (when the server still
/// takes it), tell the agent why, and sign out, which switches every feature off (`license_gate`). Signing in again
/// needs the admin: the server refuses this PC's heartbeats and its installer's enrolment from now on.
pub fn switched_off(client: Option<&client::Client>, why: &str) {
    crate::log_error!("[server] switched off by the admin: {why}");
    if let Some(c) = client {
        flush(c);
    }
    show_message(why);
    sign_out();
    conn::idle();
    publish_link();
}

/// Tells the window how the link to the Admin Server is doing (called after every heartbeat).
pub fn publish_link() {
    let link = crate::ipc::LinkWire {
        state: conn::state(),
        last_ok: conn::last_ok(),
        waiting: (outbox::count() + recordings::waiting()) as u32,
        why: conn::why(),
    };
    if live().link != link {
        update_live(|l| l.link = link);
    }
}

/// The policy's feature modes now (all "agent's choice" without a server or a valid policy). Called by the engine's
/// license gate every few seconds; also tells the window what the policy's settings mean for it (Quit, pre-shift)
/// and the tray whether Quit is allowed.
pub fn rules_now() -> crate::license_gate::Rules {
    let policy = if has_server() { policy::current() } else { None };
    let rules = policy.as_ref().map(|p| p.rules()).unwrap_or_default();
    let s = policy.map(|p| p.settings).unwrap_or_default();
    let no_quit = !s.can_quit;
    let hide_preshift = s.preshift == "off";
    // Read only when the policy asks for it (one small file every few seconds).
    let preshift_due = s.preshift == "required" && !crate::voice_test::preshift_passed_today();
    crate::tray::set_quit_allowed(!no_quit);
    let no_password = s.no_password();
    let (record_sides, record_method, keep_days) = (s.sides(), s.method(), s.keep_days);
    let password_hash = s.settings_password_hash;
    let l = live();
    if l.rules != rules
        || l.no_quit != no_quit
        || l.hide_preshift != hide_preshift
        || l.preshift_due != preshift_due
        || l.no_password != no_password
        || l.password_hash != password_hash
        || l.record_sides != record_sides
        || l.record_method != record_method
        || l.keep_days != keep_days
    {
        update_live(|l| {
            l.rules = rules;
            l.no_quit = no_quit;
            l.hide_preshift = hide_preshift;
            l.preshift_due = preshift_due;
            l.no_password = no_password;
            l.password_hash = password_hash;
            l.record_sides = record_sides;
            l.record_method = record_method;
            l.keep_days = keep_days;
        });
    }
    rules
}

/// Quitting is allowed (the policy's `can_quit`; always without a policy).
pub fn quit_allowed() -> bool {
    !live().no_quit
}

/// `%LOCALAPPDATA%\ClearSpeak\<name>`: where the link keeps its own files (never in settings.json, which the window
/// may overwrite at any moment).
pub fn local_file(name: &str) -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("ClearSpeak").join(name))
}

/// This PC has an Admin Server address (from anywhere: env, `agent.json`, activation, build).
pub fn has_server() -> bool {
    !crate::online_license::server_url().is_empty()
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub(crate) fn now_secs() -> u64 {
    now_ms() / 1000
}

/// Writes `text` to `path` through a temporary file, so a crash never leaves half a file.
pub(crate) fn write_atomic(path: &std::path::Path, text: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}
