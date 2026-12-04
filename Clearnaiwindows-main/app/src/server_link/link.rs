//! Starts the link in the engine. Its main thread fetches the policy (at start, when the server says there is a newer
//! one, and every few hours) and uploads the logs once a day; the heartbeat, the outbox and the recordings have
//! their own threads. Only started when this PC has a server address.

use std::time::{Duration, Instant};

/// Fetch the policy at least this often even without a hint from the server.
const POLICY_EVERY: Duration = Duration::from_secs(6 * 3600);

/// Ask for the policy now (a `refresh_policy` command or a higher `policy_ver`).
static POLICY_NOW: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn request_policy() {
    POLICY_NOW.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn take_policy_request() -> bool {
    POLICY_NOW.swap(false, std::sync::atomic::Ordering::Relaxed)
}

/// Engine start: the start itself, the cause of a crash before it, and this PC's inventory, as events (only kept
/// when the link is on; see `outbox::enabled`).
pub fn engine_started(log_dir: &std::path::Path, devices: &crate::shared::DeviceList) {
    use super::{events, outbox};
    if !super::has_server() {
        return;
    }
    // A notice, not an error (before 0.3.4 it was sent as an "error" and counted as one in Reports).
    outbox::add("status", events::error("engine.start", &format!("ClearSpeak {} started", crate::online_license::APP_VERSION)));
    if let Some(cause) = crate::crash::take_last_crash(log_dir) {
        outbox::add("error", events::error("crash", &cause));
    }
    let inv = events::Inventory {
        os: crate::diag::windows_version(),
        cpu: std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_default(),
        ram_mb: None,
        audio_devices: devices.capture.iter().chain(devices.render.iter()).map(|d| d.label.clone()).collect(),
    };
    outbox::add("inventory", events::inventory(&inv));
}

/// Starts the link in the engine. Nothing at all happens on a PC without a server address.
/// `state` reads the engine's switches and call for the heartbeat.
pub fn spawn(state: Box<dyn Fn() -> super::heartbeat::EngineState + Send>) {
    if !super::has_server() {
        return;
    }
    super::enrol::spawn_if_needed();
    super::outbox::spawn_uploader();
    super::recordings::spawn_uploader();
    super::heartbeat::spawn(state);
    let _ = std::thread::Builder::new().name("clearspeak-server-link".into()).spawn(|| {
        // Let the PC settle after sign-in (network, Wi-Fi) first.
        std::thread::sleep(Duration::from_secs(15));
        let mut next_policy = Instant::now();
        let mut failures = 0u32;
        let mut next_logs = Instant::now() + Duration::from_secs(120);
        let mut seen = super::conn::wake_gen();
        loop {
            if super::conn::woke(&mut seen) {
                // Back online: missed logs and a policy that may have changed meanwhile, now.
                next_logs = Instant::now();
                failures = 0;
                next_policy = Instant::now();
            }
            if let Some(client) = super::client::Client::load() {
                if Instant::now() >= next_logs {
                    next_logs = Instant::now() + Duration::from_secs(600);
                    super::logs::daily(&client, &crate::setup::app_data_dir());
                }
                if take_policy_request() || Instant::now() >= next_policy {
                    match super::policy::fetch(&client) {
                        Ok(_) => {
                            failures = 0;
                            next_policy = Instant::now() + POLICY_EVERY;
                        }
                        Err(e) => {
                            let wait = super::enrol::retry_secs(failures).max(60);
                            failures += 1;
                            crate::log_info!("[server] policy fetch failed ({e}); retry in {wait} s");
                            next_policy = Instant::now() + Duration::from_secs(wait);
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    });
}
