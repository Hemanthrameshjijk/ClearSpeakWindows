//! The link to the customer's own Admin Server ("Agent API v2", the server repo's `docs/agent-api-v2.md`): enrolment,
//! the admin's policy, events, logs, live status and commands, recordings, transcripts, live listen and updates.
//!
//! All of it is additive. A PC with no server address (no `%ProgramData%\ClearSpeak\agent.json`, nothing saved at
//! activation, no `CLEARSPEAK_LICENSE_URL`) never starts any of this and behaves exactly as before.
//!
//! * [`agent`]: `agent.json`, written by the installer (the app only reads it).
//! * [`sign`] and [`client`]: the signed requests every v2 call except enrolment uses.
//!
//! Network work runs on its own threads in the engine process; audio threads never wait on it.

pub mod agent;
pub mod client;
pub mod sign;

use std::path::PathBuf;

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
