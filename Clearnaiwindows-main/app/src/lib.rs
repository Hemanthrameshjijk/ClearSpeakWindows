//! ClearSpeak for Windows: one library, two programs.
//!
//! * `clearspeak-engine.exe` (`bin/clearspeak-engine.rs` -> [`host`]): the background engine. Runs the audio pipelines,
//!   the tray icon, the mute hotkey and autostart, owns `settings.json`, and serves the pipe described in [`ipc`].
//!   It has no window, so closing the window never interrupts the audio.
//! * `clearspeak.exe` (`bin/clearspeak.rs` -> [`remote`] + [`gui`]): the window. It connects to the engine (starting it if
//!   needed), shows what the engine reports and sends it commands.
//!
//! See `docs/VIRTUAL_DEVICES.md` for the virtual audio cable setup the audio path needs, and `engine.rs` / `gui.rs`
//! for the pipeline and the window.
//!
//! # Portable vs Windows-only
//!
//! `settings`, `status_ui`, `shared`, `ui_logic`, `ipc` (the messages) and `gui` are ordinary portable Rust and build
//! and test anywhere. `engine`, `host` and the pipe halves of `ipc`/`remote` only exist on Windows.

pub mod call_form;
pub mod call_log;
pub mod call_recorder;
pub mod call_session;
pub mod clock_guard;
pub mod crash;
pub mod dev_code;
pub mod device_id;
pub mod dpapi;
pub mod perf_governor;
pub mod preshift;
pub mod exposure_store;
pub mod device_rules;
pub mod diag;
pub mod gui;
pub mod ipc;
pub mod license_gate;
pub mod license_key;
pub mod online_license;
pub mod logging;
pub mod server_link;
pub mod settings;
pub mod setup;
pub mod shared;
pub mod status_ui;
pub mod sysutil;
pub mod tray;
pub mod transcript_files;
pub mod ui_logic;
pub mod updater;
pub mod vicidial;
pub mod vicidial_screen;
pub mod voice_test;
pub mod voice_auto;
pub mod wav;

#[cfg(windows)]
pub mod driver_pipe;
#[cfg(windows)]
pub mod driver_speaker;
#[cfg(windows)]
pub mod test_input;
#[cfg(windows)]
pub mod engine;
#[cfg(windows)]
pub mod host;
#[cfg(windows)]
pub mod phone_host;
#[cfg(windows)]
pub mod remote;
/// Every speaker-side combination on a test call (run by hand: see the file).
#[cfg(all(windows, test))]
mod speaker_check;

/// Non-Windows stand-in: there is no engine to talk to, so every call is a no-op.
#[cfg(not(windows))]
pub mod remote {
    pub fn send(_msg: crate::ipc::ClientMsg) {}
    pub fn save_settings(_settings: &crate::settings::Settings) {}
    pub fn take_show_request() -> Option<crate::ipc::ShowMode> {
        None
    }
    pub fn launch_mode() -> Option<crate::ipc::ShowMode> {
        None
    }
}
