//! Signed requests: every v2 call except enrolment carries
//!
//! ```text
//! X-Device-Id:  <device_id>
//! X-Timestamp:  <unix milliseconds>
//! X-Signature:  base64url(Ed25519(METHOD \n PATH_AND_QUERY \n X-Timestamp \n hex(sha256(body))))
//! ```
//!
//! signed with this PC's device key. The server refuses a (device, timestamp) pair it has seen, so one process-wide
//! counter makes sure no two requests share a millisecond.

use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering};

static LAST_TS: AtomicU64 = AtomicU64::new(0);

/// `max(now_ms, last + 1)`, process-wide.
pub fn next_timestamp(now_ms: u64) -> u64 {
    let mut out = 0;
    let _ = LAST_TS.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |last| {
        out = now_ms.max(last + 1);
        Some(out)
    });
    out
}

pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(DIGITS[(b >> 4) as usize] as char);
        s.push(DIGITS[(b & 15) as usize] as char);
    }
    s
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// The exact text that is signed.
pub fn signing_string(method: &str, path_and_query: &str, ts: u64, body: &[u8]) -> String {
    format!("{method}\n{path_and_query}\n{ts}\n{}", sha256_hex(body))
}

/// The three headers for one request.
pub fn headers(key: &license::online::DeviceKey, device_id: &str, method: &str, path_and_query: &str, ts: u64, body: &[u8]) -> [(&'static str, String); 3] {
    let sig = key.sign(signing_string(method, path_and_query, ts, body).as_bytes());
    [("X-Device-Id", device_id.to_string()), ("X-Timestamp", ts.to_string()), ("X-Signature", sig)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_signing_string_is_exactly_as_the_contract_says() {
        // sha256("") is well known.
        assert_eq!(
            signing_string("POST", "/v2/agent/policy", 1_796_000_000_123, b""),
            "POST\n/v2/agent/policy\n1796000000123\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            signing_string("GET", "/v2/agent/logs?name=clearspeak.log&day=2026-11-30", 5, b"abc"),
            "GET\n/v2/agent/logs?name=clearspeak.log&day=2026-11-30\n5\nba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn headers_carry_a_signature_of_the_string() {
        use base64::Engine;
        let k = license::online::DeviceKey::generate();
        let h = headers(&k, "dev-1", "POST", "/v2/agent/events", 42, b"{}");
        assert_eq!(h[0], ("X-Device-Id", "dev-1".to_string()));
        assert_eq!(h[1], ("X-Timestamp", "42".to_string()));
        let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(&h[2].1).unwrap();
        assert_eq!(sig.len(), 64);
        assert_eq!(h[2].1, k.sign(signing_string("POST", "/v2/agent/events", 42, b"{}").as_bytes()));
    }

    #[test]
    fn the_counter_never_repeats_or_goes_back() {
        let a = next_timestamp(1_000);
        let b = next_timestamp(1_000);
        let c = next_timestamp(5);
        assert!(b > a && c > b, "{a} {b} {c}");
        let far = next_timestamp(u64::MAX / 4);
        assert_eq!(far, u64::MAX / 4, "a later clock is taken as it is");
        let threads: Vec<_> = (0..4).map(|_| std::thread::spawn(|| (0..200).map(|_| next_timestamp(7)).collect::<Vec<_>>())).collect();
        let mut all: Vec<u64> = threads.into_iter().flat_map(|t| t.join().unwrap()).collect();
        let n = all.len();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), n, "no two requests share a millisecond");
    }
}
