//! Store and forward: events are appended to a local outbox first (`%LOCALAPPDATA%\ClearSpeak\outbox\events.jsonl`,
//! one JSON event per line) and uploaded in batches to `POST /v2/agent/events` every 60 s or at 50 events. Acked
//! events are removed. The outbox is capped by the policy's `outbox_mb` (default 50 MB): when full, `perf` events go
//! first, then the oldest of the others, and `call.summary` events are never dropped.
//!
//! Only the engine writes the outbox. Other processes (the window, the voice test helper) drop an event as its own
//! small file (`drop-*.json`, see [`drop_event`]) and the engine takes it in, so `seq` grows by one per event per
//! device whoever made it.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const FILE: &str = "events.jsonl";
const STATE: &str = "state.json";
const BATCH_MAX: usize = 200;
const BATCH_BYTES: usize = 1_000_000;
const UPLOAD_EVERY: Duration = Duration::from_secs(60);
const UPLOAD_AT: usize = 50;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub id: String,
    pub seq: u64,
    #[serde(rename = "type")]
    pub kind: String,
    pub ts: u64,
    pub body: serde_json::Value,
}

/// An event from another process, before it has an id and a number.
#[derive(Serialize, Deserialize)]
struct Dropped {
    #[serde(rename = "type")]
    kind: String,
    ts: u64,
    body: serde_json::Value,
}

#[derive(Serialize, Deserialize, Default)]
struct State {
    seq: u64,
}

/// Guards the outbox files inside the engine.
static LOCK: Mutex<()> = Mutex::new(());
/// Events added since the last upload.
static PENDING: AtomicUsize = AtomicUsize::new(0);

fn dir() -> Option<PathBuf> {
    super::local_file("outbox")
}

/// A random (version 4) UUID.
pub fn uuid() -> String {
    let mut b = [0u8; 16];
    if getrandom::getrandom(&mut b).is_err() {
        // No system randomness (never seen): the clock and a counter still make it unique on this PC.
        static N: AtomicUsize = AtomicUsize::new(0);
        let t = super::now_ms() as u128 * 1_000_003 + N.fetch_add(1, Ordering::Relaxed) as u128;
        b = t.to_le_bytes();
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = super::sign::hex(&b);
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// Events are kept only for a server that speaks this API: `agent.json` is there or a policy came from it. A PC
/// activated on a server without v2 (or with no server at all) keeps no outbox.
pub fn enabled() -> bool {
    super::has_server() && (super::agent::present() || super::policy::current().is_some())
}

/// Adds an event (engine only). Never blocks on the network; does nothing when the link is off.
pub fn add(kind: &str, body: serde_json::Value) {
    if !enabled() {
        return;
    }
    add_at(kind, super::now_ms(), body);
}

fn add_at(kind: &str, ts: u64, body: serde_json::Value) {
    let Some(dir) = dir() else { return };
    let _g = LOCK.lock();
    let _ = std::fs::create_dir_all(&dir);
    let state_path = dir.join(STATE);
    let mut st: State = std::fs::read_to_string(&state_path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    st.seq += 1;
    let ev = Event { id: uuid(), seq: st.seq, kind: kind.to_string(), ts, body };
    let Ok(line) = serde_json::to_string(&ev) else { return };
    use std::io::Write;
    let ok = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(FILE)).and_then(|mut f| writeln!(f, "{line}"));
    if ok.is_ok() {
        if let Ok(t) = serde_json::to_vec(&st) {
            let _ = super::write_atomic(&state_path, &t);
        }
        PENDING.fetch_add(1, Ordering::Relaxed);
    }
}

/// Any process: leaves an event for the engine to add (it gives it its id and number).
pub fn drop_event(kind: &str, body: serde_json::Value) {
    if !enabled() {
        return;
    }
    let Some(dir) = dir() else { return };
    let d = Dropped { kind: kind.to_string(), ts: super::now_ms(), body };
    if let Ok(t) = serde_json::to_vec(&d) {
        let _ = super::write_atomic(&dir.join(format!("drop-{}.json", uuid())), &t);
    }
}

/// Takes in the events other processes dropped, oldest first.
fn take_drops() {
    let Some(dir) = dir() else { return };
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    let mut drops: Vec<(u64, PathBuf, Option<Dropped>)> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("drop-") && n.to_string_lossy().ends_with(".json")))
        .map(|p| {
            let d: Option<Dropped> = std::fs::read(&p).ok().and_then(|b| serde_json::from_slice(&b).ok());
            (d.as_ref().map_or(0, |d| d.ts), p, d)
        })
        .collect();
    drops.sort_by_key(|d| d.0);
    for (_, p, d) in drops {
        if let Some(d) = d {
            add_at(&d.kind, d.ts, d.body);
        }
        let _ = std::fs::remove_file(p);
    }
}

fn read_all() -> Vec<Event> {
    let Some(p) = dir().map(|d| d.join(FILE)) else { return Vec::new() };
    std::fs::read_to_string(p).map(|t| parse_lines(&t)).unwrap_or_default()
}

/// One event per line; a damaged line (cut off by a crash) is skipped.
pub fn parse_lines(text: &str) -> Vec<Event> {
    text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

fn write_all(events: &[Event]) {
    let Some(p) = dir().map(|d| d.join(FILE)) else { return };
    let mut text = String::new();
    for e in events {
        if let Ok(l) = serde_json::to_string(e) {
            text.push_str(&l);
            text.push('\n');
        }
    }
    let _ = super::write_atomic(&p, text.as_bytes());
}

fn size_of(e: &Event) -> usize {
    serde_json::to_string(e).map(|s| s.len() + 1).unwrap_or(0)
}

/// Keeps the outbox under `cap` bytes: drops `perf` events (oldest first), then the oldest of the others except
/// `call.summary`, which is never dropped. Returns how many were dropped. Pure.
pub fn trim(events: &mut Vec<Event>, cap: usize) -> usize {
    let mut total: usize = events.iter().map(size_of).sum();
    let mut dropped = 0;
    for pass in 0..2 {
        let mut i = 0;
        while total > cap && i < events.len() {
            let e = &events[i];
            let victim = if pass == 0 { e.kind == "perf" } else { e.kind != "call.summary" };
            if victim {
                total -= size_of(e);
                events.remove(i);
                dropped += 1;
            } else {
                i += 1;
            }
        }
    }
    dropped
}

/// The next batch to send: at most 200 events and about 1 MB. Pure.
pub fn batch(events: &[Event]) -> &[Event] {
    let mut bytes = 0;
    let mut n = 0;
    for e in events.iter().take(BATCH_MAX) {
        bytes += size_of(e);
        if n > 0 && bytes > BATCH_BYTES {
            break;
        }
        n += 1;
    }
    &events[..n]
}

/// How many events wait to be sent (for the heartbeat).
pub fn count() -> usize {
    let _g = LOCK.lock();
    read_all().len()
}

/// One upload round: takes in dropped events, trims to the cap, sends batches until done or a failure.
fn upload_round(client: &super::client::Client, cap: usize) -> Result<(), super::client::CallError> {
    #[derive(Deserialize)]
    struct Reply {
        #[serde(default)]
        acked: Vec<String>,
    }
    take_drops();
    let mut events = {
        let _g = LOCK.lock();
        let mut events = read_all();
        let dropped = trim(&mut events, cap);
        if dropped > 0 {
            crate::log_info!("[server] outbox full: {dropped} older event(s) dropped");
            write_all(&events);
        }
        events
    };
    PENDING.store(0, Ordering::Relaxed);
    // The lock is never held during a request: producers (the engine's tick thread) must not wait on the network.
    while !events.is_empty() {
        let body = serde_json::json!({ "events": batch(&events) });
        let r: Reply = client.post("/v2/agent/events", &body)?;
        if r.acked.is_empty() {
            break; // nothing taken: try again next round rather than loop
        }
        events.retain(|e| !r.acked.contains(&e.id));
        let _g = LOCK.lock();
        let mut now = read_all();
        now.retain(|e| !r.acked.contains(&e.id));
        write_all(&now);
    }
    Ok(())
}

/// Sends everything waiting now (before a sign-out).
pub fn flush(client: &super::client::Client) -> Result<(), super::client::CallError> {
    let cap = (super::policy::settings().outbox_mb.max(1) as usize).saturating_mul(1024 * 1024);
    upload_round(client, cap)
}

/// The uploader thread (engine). Sends every 60 s, or sooner at 50 new events; waits longer while offline, and sends
/// at once when the connection comes back (`conn::wake_gen`).
pub fn spawn_uploader() {
    let _ = std::thread::Builder::new().name("clearspeak-outbox".into()).spawn(|| {
        let mut last = Instant::now();
        let mut failures = 0u32;
        let mut wait = UPLOAD_EVERY;
        let mut seen = super::conn::wake_gen();
        loop {
            std::thread::sleep(Duration::from_secs(5));
            if super::conn::woke(&mut seen) {
                failures = 0;
                wait = Duration::ZERO;
            }
            let due = last.elapsed() >= wait || (failures == 0 && PENDING.load(Ordering::Relaxed) >= UPLOAD_AT);
            if !due || !enabled() {
                continue;
            }
            last = Instant::now();
            let Some(client) = super::client::Client::load() else { continue };
            let cap = (super::policy::settings().outbox_mb.max(1) as usize).saturating_mul(1024 * 1024);
            match upload_round(&client, cap) {
                Ok(()) => {
                    failures = 0;
                    wait = UPLOAD_EVERY;
                }
                Err(e) => {
                    wait = Duration::from_secs(super::enrol::retry_secs(failures).max(60));
                    failures += 1;
                    if failures <= 3 || failures % 10 == 0 {
                        crate::log_info!("[server] events not sent ({e}); retry in {} s", wait.as_secs());
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(seq: u64, kind: &str) -> Event {
        Event { id: format!("id{seq}"), seq, kind: kind.into(), ts: seq, body: serde_json::json!({"x": "y".repeat(50)}) }
    }

    #[test]
    fn uuids_are_version_4_and_differ() {
        let a = uuid();
        assert_eq!(a.len(), 36);
        assert_eq!(&a[14..15], "4");
        assert!(matches!(&a[19..20], "8" | "9" | "a" | "b"));
        assert_ne!(a, uuid());
    }

    #[test]
    fn an_event_is_the_contract_shape() {
        let v = serde_json::to_value(ev(3, "call.summary")).unwrap();
        assert_eq!(v["type"], "call.summary");
        assert_eq!(v["seq"], 3);
        assert!(v.get("kind").is_none());
        let back = parse_lines(&format!("{}\n{{broken\n", serde_json::to_string(&ev(4, "perf")).unwrap()));
        assert_eq!(back.len(), 1, "a damaged line is skipped");
    }

    #[test]
    fn a_full_outbox_drops_perf_first_and_never_call_summaries() {
        let mut v = vec![ev(1, "call.summary"), ev(2, "perf"), ev(3, "error"), ev(4, "perf"), ev(5, "call.summary")];
        let one = size_of(&v[0]);
        assert_eq!(trim(&mut v, one * 3), 2);
        assert_eq!(v.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 3, 5], "the perf events went");
        assert_eq!(trim(&mut v, one * 2), 1);
        assert_eq!(v.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 5]);
        assert_eq!(trim(&mut v, 0), 0, "call summaries stay even over the cap");
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn batches_are_at_most_200_events() {
        let v: Vec<Event> = (0..450).map(|i| ev(i, "perf")).collect();
        assert_eq!(batch(&v).len(), 200);
        assert_eq!(batch(&v[400..]).len(), 50);
        assert!(batch(&[]).is_empty());
    }
}
