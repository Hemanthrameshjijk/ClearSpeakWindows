//! Call recordings and transcripts to the Admin Server, after the call.
//!
//! When a recorded call ends the engine queues it ([`queue_call`]); the uploader thread then sends
//! * the WAV, when the policy's `recording` is not `never`: in parts of at most 8 MB to
//!   `POST /v2/agent/recordings?call_id=..&part=n&parts=..&sha256=..&format=wav&start=..&duration_s=..`, resumable
//!   (parts the server has are remembered and not sent again); the local copy is deleted after `complete`;
//! * the transcript, when the policy's `transcript_upload` is on: masked, to `POST /v2/agent/transcripts`.
//!
//! The queue lives in `%LOCALAPPDATA%\ClearSpeak\uploads.json`, so an upload carries on after a restart. While WAVs
//! waiting to go take more than `recording_disk_mb`, the oldest are dropped.

use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

pub const PART_BYTES: u64 = 8 * 1024 * 1024;
const FILE: &str = "uploads.json";
/// The recorder finishes the file and the transcript writes its last lines (up to a minute) before an upload starts.
const SETTLE_SECS: u64 = 90;

static LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Pending {
    pub call_id: String,
    pub wav: String,
    pub jsonl: String,
    pub start_ms: u64,
    /// When the call ended (unix s).
    pub ended: u64,
    pub sha256: String,
    pub received: Vec<u64>,
    pub rec_done: bool,
    pub tx_done: bool,
}

/// How many parts a file of `len` bytes is sent in (at least one). Pure.
pub fn part_count(len: u64) -> u64 {
    len.div_ceil(PART_BYTES).max(1)
}

/// The next part the server does not have yet. Pure.
pub fn next_part(parts: u64, received: &[u64]) -> Option<u64> {
    (0..parts).find(|p| !received.contains(p))
}

/// Seconds of a 16 kHz 16-bit stereo WAV with a 44-byte header.
pub fn wav_seconds(len: u64) -> u64 {
    len.saturating_sub(44) / (crate::call_recorder::RATE as u64 * 4)
}

/// The path and query of one part's upload. Pure.
pub fn part_path(p: &Pending, part: u64, parts: u64, duration_s: u64) -> String {
    format!(
        "/v2/agent/recordings?call_id={}&part={part}&parts={parts}&sha256={}&format=wav&start={}&duration_s={duration_s}",
        p.call_id, p.sha256, p.start_ms
    )
}

fn load() -> Vec<Pending> {
    super::local_file(FILE).and_then(|p| std::fs::read_to_string(p).ok()).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save(list: &[Pending]) {
    if let (Some(p), Ok(t)) = (super::local_file(FILE), serde_json::to_vec_pretty(list)) {
        let _ = super::write_atomic(&p, &t);
    }
}

/// A recorded call ended (engine): queue its WAV and transcript for the server when the policy wants either.
/// `stem` is the call's file name without extension; `call_id` the id its `call.summary` event carries.
pub fn queue_call(stem: &Path, start_ms: u64, call_id: &str) {
    if !super::outbox::enabled() {
        return;
    }
    let s = super::policy::settings();
    if !s.records() && !s.transcript_upload {
        return;
    }
    let with = |ext: &str| asr_onnx::pipeline::stem_with(stem, ext).to_string_lossy().into_owned();
    let _g = LOCK.lock();
    let mut list = load();
    list.push(Pending {
        call_id: call_id.to_string(),
        wav: if s.records() { with("wav") } else { String::new() },
        jsonl: if s.transcript_upload { with("jsonl") } else { String::new() },
        start_ms,
        ended: super::now_secs(),
        rec_done: !s.records(),
        tx_done: !s.transcript_upload,
        ..Default::default()
    });
    save(&list);
}

fn read_part(path: &Path, part: u64) -> std::io::Result<Vec<u8>> {
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(part * PART_BYTES))?;
    let mut buf = Vec::with_capacity(PART_BYTES as usize);
    f.take(PART_BYTES).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Sends what is left of one recording. Ok(true) = complete.
fn send_recording(client: &super::client::Client, p: &mut Pending) -> Result<bool, String> {
    #[derive(Deserialize)]
    struct Reply {
        #[serde(default)]
        received: Vec<u64>,
        #[serde(default)]
        complete: bool,
    }
    let path = PathBuf::from(&p.wav);
    let len = std::fs::metadata(&path).map_err(|e| format!("recording missing: {e}"))?.len();
    if p.sha256.is_empty() {
        p.sha256 = super::update::file_sha256(&path).map_err(|e| e.to_string())?;
    }
    let parts = part_count(len);
    while let Some(part) = next_part(parts, &p.received) {
        let body = read_part(&path, part).map_err(|e| e.to_string())?;
        let r: Reply = client.post_raw(&part_path(p, part, parts, wav_seconds(len)), &body, "application/octet-stream").map_err(|e| e.to_string())?;
        if r.complete {
            return Ok(true);
        }
        if !p.received.contains(&part) {
            p.received.push(part);
        }
        for x in r.received {
            if !p.received.contains(&x) {
                p.received.push(x);
            }
        }
    }
    // Every part sent and still not complete: the server's checksum did not match; start over next round.
    p.received.clear();
    Err("the server did not confirm the whole recording".into())
}

fn send_transcript(client: &super::client::Client, p: &Pending) -> Result<(), String> {
    let text = std::fs::read_to_string(&p.jsonl).map_err(|e| format!("transcript missing: {e}"))?;
    let _: serde_json::Value = client.post("/v2/agent/transcripts", &super::transcripts::body(&p.call_id, &text)).map_err(|e| e.to_string())?;
    Ok(())
}

/// Drops the oldest waiting WAVs while they take more than `cap_mb`. Returns the paths to delete. Pure.
pub fn over_cap(list: &mut [Pending], sizes: &[u64], cap_mb: u64) -> Vec<String> {
    let cap = cap_mb.saturating_mul(1024 * 1024);
    let mut total: u64 = list.iter().zip(sizes).filter(|(p, _)| !p.rec_done).map(|(_, s)| *s).sum();
    let mut out = Vec::new();
    for (p, s) in list.iter_mut().zip(sizes) {
        if total <= cap {
            break;
        }
        if !p.rec_done {
            total -= s;
            p.rec_done = true;
            out.push(p.wav.clone());
        }
    }
    out
}

/// Calls whose recording or transcript still waits to be sent.
pub fn waiting() -> usize {
    let _g = LOCK.lock();
    load().iter().filter(|p| !(p.rec_done && p.tx_done)).count()
}

/// Sends the finished calls now (before a sign-out).
pub fn flush(client: &super::client::Client) {
    round(client);
}

/// One round over the queue. False when the server could not be reached (try again later).
fn round(client: &super::client::Client) -> bool {
    let mut list = {
        let _g = LOCK.lock();
        load()
    };
    if list.is_empty() {
        return true;
    }
    let mut reached = true;
    let policy = super::policy::settings();
    let sizes: Vec<u64> = list.iter().map(|p| std::fs::metadata(&p.wav).map(|m| m.len()).unwrap_or(0)).collect();
    for path in over_cap(&mut list, &sizes, policy.recording_disk_mb) {
        crate::log_info!("[server] recordings waiting to upload passed {} MB: the oldest is not uploaded", policy.recording_disk_mb);
        let _ = std::fs::remove_file(path);
    }
    let now = super::now_secs();
    for p in list.iter_mut().filter(|p| now >= p.ended + SETTLE_SECS) {
        if !p.rec_done {
            match send_recording(client, p) {
                Ok(true) => {
                    p.rec_done = true;
                    let _ = std::fs::remove_file(&p.wav);
                    crate::log_info!("[server] call recording uploaded");
                }
                Ok(false) => {}
                Err(e) if e.starts_with("recording missing") => p.rec_done = true,
                Err(e) => {
                    crate::log_info!("[server] call recording not uploaded yet ({e})");
                    reached = false;
                    break; // probably offline: try again next round
                }
            }
        }
        if !p.tx_done {
            match send_transcript(client, p) {
                Ok(()) => p.tx_done = true,
                Err(e) if e.starts_with("transcript missing") => p.tx_done = true,
                Err(e) => {
                    crate::log_info!("[server] transcript not uploaded yet ({e})");
                    reached = false;
                    break;
                }
            }
        }
    }
    // Merge with calls queued meanwhile (by id), and forget the finished ones.
    let _g = LOCK.lock();
    let mut now_list = load();
    for q in now_list.iter_mut() {
        if let Some(p) = list.iter().find(|p| p.call_id == q.call_id) {
            *q = p.clone();
        }
    }
    now_list.retain(|p| !(p.rec_done && p.tx_done));
    save(&now_list);
    reached
}

/// The uploader thread (engine): a round every minute; while the server cannot be reached, less often (up to every
/// 15 min), and at once when the connection comes back (`conn::wake_gen`).
pub fn spawn_uploader() {
    let _ = std::thread::Builder::new().name("clearspeak-recordings".into()).spawn(|| {
        let mut seen = super::conn::wake_gen();
        let mut failures = 0u32;
        let mut next = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            std::thread::sleep(Duration::from_secs(5));
            if super::conn::woke(&mut seen) {
                failures = 0;
                next = std::time::Instant::now();
            }
            if std::time::Instant::now() < next || !super::outbox::enabled() {
                continue;
            }
            let Some(client) = super::client::Client::load() else {
                next = std::time::Instant::now() + Duration::from_secs(60);
                continue;
            };
            if round(&client) {
                failures = 0;
                next = std::time::Instant::now() + Duration::from_secs(60);
            } else {
                next = std::time::Instant::now() + Duration::from_secs(super::enrol::retry_secs(failures).max(60));
                failures += 1;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_of_8_mb_and_resuming() {
        assert_eq!(part_count(0), 1);
        assert_eq!(part_count(PART_BYTES), 1);
        assert_eq!(part_count(PART_BYTES + 1), 2);
        assert_eq!(next_part(3, &[0, 2]), Some(1));
        assert_eq!(next_part(3, &[0, 1, 2]), None);
        assert_eq!(wav_seconds(44 + 64_000 * 10), 10);
        let p = Pending { call_id: "c1".into(), sha256: "ab".into(), start_ms: 5, ..Default::default() };
        assert_eq!(part_path(&p, 1, 3, 60), "/v2/agent/recordings?call_id=c1&part=1&parts=3&sha256=ab&format=wav&start=5&duration_s=60");
    }

    #[test]
    fn the_disk_cap_drops_the_oldest_waiting_recordings() {
        let mb = 1024 * 1024;
        let mut list = vec![
            Pending { wav: "a".into(), ..Default::default() },
            Pending { wav: "b".into(), rec_done: true, ..Default::default() },
            Pending { wav: "c".into(), ..Default::default() },
            Pending { wav: "d".into(), ..Default::default() },
        ];
        let gone = over_cap(&mut list, &[3 * mb, 9 * mb, 3 * mb, 3 * mb], 6);
        assert_eq!(gone, vec!["a".to_string()]);
        assert!(list[0].rec_done && !list[2].rec_done);
        assert!(over_cap(&mut list, &[3 * mb, 9 * mb, 3 * mb, 3 * mb], 6).is_empty());
    }
}
