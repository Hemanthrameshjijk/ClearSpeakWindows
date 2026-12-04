//! Live listen: on `listen.start {session}` the engine sends the call audio as it happens, about 0.5 s per request,
//! to `POST /v2/agent/listen/<session>?seq=<n>` (16 kHz 16-bit little-endian PCM, stereo interleaved, left agent,
//! right caller), until the server answers `{"continue": false}`, `listen.stop` arrives or the line closes. Nothing is
//! written to disk. A supervisor may listen whenever a call app holds the line (the microphone), not only once a call
//! is recognised: on an always-open dialer line the customer may not have spoken yet. When the PC stops on its own it
//! tells the server why (`?end=<reason>`), so the listening page can say so. The audio comes from the call recorder's writer thread (`CallRecorder::take_listen`), never from
//! the audio threads directly.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

static TAP: OnceLock<crate::call_recorder::CallRecorder> = OnceLock::new();
/// The engine's view of the call (set every second by its tick thread).
static IN_CALL: AtomicBool = AtomicBool::new(false);
/// A call app holds the microphone (the line), set every second by the tick thread.
static LINE_OPEN: AtomicBool = AtomicBool::new(false);
/// The session being sent ("" = none) and a number that changes with each start, so an old sender stops.
static SESSION: Mutex<String> = Mutex::new(String::new());
static GENERATION: AtomicU64 = AtomicU64::new(0);

const CHUNK: Duration = Duration::from_millis(500);
/// Give up after this many requests in a row did not get through.
const MAX_FAILURES: u32 = 10;

/// The engine hands over its call recorder (where the audio is taken from).
pub fn set_tap(rec: crate::call_recorder::CallRecorder) {
    let _ = TAP.set(rec);
}

pub fn set_in_call(on: bool) {
    IN_CALL.store(on, Ordering::Relaxed);
}

pub fn in_call() -> bool {
    IN_CALL.load(Ordering::Relaxed)
}

pub fn set_line_open(on: bool) {
    LINE_OPEN.store(on, Ordering::Relaxed);
}

/// There is something to listen to: a call, or a call app holding the line.
fn can_listen() -> bool {
    in_call() || LINE_OPEN.load(Ordering::Relaxed)
}

/// A supervisor is listening now (the caller's side is then captured even with recording off).
pub fn active() -> bool {
    SESSION.lock().map(|s| !s.is_empty()).unwrap_or(false)
}

/// A session id is put in the URL as it is: only letters, digits, '-' and '_' are taken.
pub fn valid_session(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Interleaved samples as little-endian bytes. Pure.
pub fn pcm_bytes(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

fn set_notice(on: bool) {
    let show = on && super::policy::settings().show_listen_notice;
    super::update_live(|l| l.listening = show);
}

pub fn start(session: &str) -> Result<(), String> {
    if !valid_session(session) {
        return Err("bad session".into());
    }
    let Some(tap) = TAP.get().cloned() else { return Err("no audio in this process".into()) };
    if !can_listen() {
        return Err("not in a call".into());
    }
    let gen = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    if let Ok(mut s) = SESSION.lock() {
        *s = session.to_string();
    }
    let session = session.to_string();
    let name = session.clone();
    if let Err(e) = std::thread::Builder::new().name("clearspeak-listen".into()).spawn(move || send_loop(tap, session, gen)) {
        forget(&name);
        return Err(format!("could not start: {e}"));
    }
    Ok(())
}

/// Clears `session` if it is still the one being sent (a start that could not begin).
fn forget(session: &str) {
    if let Ok(mut s) = SESSION.lock() {
        if *s == session {
            s.clear();
        }
    }
}

/// Stops sending `session` (any session when empty).
pub fn stop(session: &str) {
    if let Ok(mut s) = SESSION.lock() {
        if session.is_empty() || *s == session {
            s.clear();
            GENERATION.fetch_add(1, Ordering::SeqCst);
        }
    }
}

fn send_loop(tap: crate::call_recorder::CallRecorder, session: String, gen: u64) {
    let Some(client) = super::client::Client::load() else {
        forget(&session);
        return;
    };
    crate::log_info!("[server] a supervisor is listening to the call");
    tap.set_listening(true);
    set_notice(true);
    let mut seq = 0u64;
    let mut failures = 0u32;
    let mut next = Instant::now() + CHUNK;
    let why = loop {
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
        next += CHUNK;
        if GENERATION.load(Ordering::SeqCst) != gen {
            break "stopped";
        }
        if !can_listen() {
            break "the call ended";
        }
        let body = pcm_bytes(&tap.take_listen());
        let r: Result<serde_json::Value, _> = client.post_raw(&format!("/v2/agent/listen/{session}?seq={seq}"), &body, "application/octet-stream");
        seq += 1;
        match r {
            Ok(v) => {
                failures = 0;
                if v.get("continue").and_then(serde_json::Value::as_bool) == Some(false) {
                    break "the server ended it";
                }
            }
            Err(_) => {
                failures += 1;
                if failures >= MAX_FAILURES {
                    break "the server could not be reached";
                }
            }
        }
        // A slow request: do not try to catch up with a burst.
        if next < Instant::now() {
            next = Instant::now();
        }
    };
    // Only the newest sender switches things off (a new start may already be running).
    if GENERATION.load(Ordering::SeqCst) == gen || why != "stopped" {
        if let Ok(mut s) = SESSION.lock() {
            if *s == session {
                s.clear();
            }
        }
    }
    if SESSION.lock().map(|s| s.is_empty()).unwrap_or(true) {
        tap.set_listening(false);
        set_notice(false);
    }
    crate::log_info!("[server] live listen ended: {why}");
    // Tell the page why the sound stopped (not needed when the server or the supervisor ended it).
    if why != "stopped" && why != "the server ended it" {
        let _ = client.post_raw::<serde_json::Value>(&format!("/v2/agent/listen/{session}?seq={seq}&end={}", end_param(why)), &[], "application/octet-stream");
    }
}

/// A reason as a URL query value (letters, digits and spaces only are sent). Pure.
fn end_param(why: &str) -> String {
    why.chars().filter(|c| c.is_ascii_alphanumeric() || *c == ' ').map(|c| if c == ' ' { "%20".to_string() } else { c.to_string() }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_and_pcm() {
        assert!(valid_session("abc-123_X"));
        assert!(!valid_session(""));
        assert!(!valid_session("../x"));
        assert!(!valid_session("a?b=c"));
        assert_eq!(pcm_bytes(&[1, -2]), vec![1, 0, 0xfe, 0xff]);
        assert_eq!(end_param("the call ended"), "the%20call%20ended");
        assert_eq!(end_param("a&b=c"), "abc");
    }
}
