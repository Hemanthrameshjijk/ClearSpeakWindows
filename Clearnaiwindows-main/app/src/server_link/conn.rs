//! Whether the Admin Server answers, as the heartbeat (every 30 s) finds it. Everything else waits on this PC while
//! the server cannot be reached (events in the outbox, recordings and transcripts in `uploads.json`, logs by day)
//! and is sent as soon as it answers again: the first good heartbeat after an outage bumps [`wake_gen`], and every
//! uploader sends at once when it sees the number change, instead of waiting out its own back-off.

use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering::Relaxed};
use std::sync::Mutex;

/// Not tried yet (no server, signed out, or the first heartbeat is still to come).
pub const UNKNOWN: u8 = 0;
pub const CONNECTED: u8 = 1;
pub const UNREACHABLE: u8 = 2;

static STATE: AtomicU8 = AtomicU8::new(UNKNOWN);
static LAST_OK: AtomicU64 = AtomicU64::new(0);
static WAKE: AtomicU32 = AtomicU32::new(0);
static WHY: Mutex<String> = Mutex::new(String::new());

/// The server answered.
pub fn ok() {
    LAST_OK.store(super::now_secs(), Relaxed);
    if let Ok(mut w) = WHY.lock() {
        w.clear();
    }
    if STATE.swap(CONNECTED, Relaxed) == UNREACHABLE {
        WAKE.fetch_add(1, Relaxed);
        crate::log_info!("[server] the Admin Server answers again: sending what waited on this PC");
    }
}

/// The server could not be reached (or answered with an error); `why` in a few words.
pub fn failed(why: &str) {
    if let Ok(mut w) = WHY.lock() {
        *w = why.chars().take(200).collect();
    }
    if STATE.swap(UNREACHABLE, Relaxed) != UNREACHABLE {
        crate::log_info!("[server] cannot reach the Admin Server ({why}); keeping everything on this PC until it answers");
    }
}

/// Nothing to talk to (signed out, no server).
pub fn idle() {
    STATE.store(UNKNOWN, Relaxed);
}

pub fn state() -> u8 {
    STATE.load(Relaxed)
}

/// When the server last answered (Unix seconds, 0 = never since the engine started).
pub fn last_ok() -> u64 {
    LAST_OK.load(Relaxed)
}

pub fn why() -> String {
    WHY.lock().map(|w| w.clone()).unwrap_or_default()
}

/// Goes up each time the connection comes back; uploaders compare it with the number they saw last.
pub fn wake_gen() -> u32 {
    WAKE.load(Relaxed)
}

/// True once when `seen` is behind [`wake_gen`] (and catches `seen` up).
pub fn woke(seen: &mut u32) -> bool {
    let now = wake_gen();
    if *seen != now {
        *seen = now;
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coming_back_wakes_the_uploaders_once() {
        let mut seen = wake_gen();
        ok();
        assert!(!woke(&mut seen), "connected from the start: nothing to catch up");
        failed("timed out");
        assert_eq!(state(), UNREACHABLE);
        assert_eq!(why(), "timed out");
        failed("timed out");
        ok();
        assert_eq!(state(), CONNECTED);
        assert!(woke(&mut seen));
        assert!(!woke(&mut seen), "only once");
        assert!(why().is_empty() && last_ok() > 0);
    }
}
