//! Online licenses: the app activates itself with a one-time code and then checks in with the license server
//! (`/v1/agent/activate`, `/v1/agent/checkin`; see the server repo's `docs/token-spec.md`, "Online licenses").
//!
//! This module is the portable part: the PC's own signing key, the exact request bodies, and the replies. The HTTP
//! call and where things are stored live in the app.
//!
//! The PC proves who it is with its own Ed25519 key: the public half is sent once at activation, every check-in is
//! signed with the private half. A copied token or device id alone is not enough to check in for this PC.

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use ed25519_dalek::{Signer, SigningKey};
use serde::{Deserialize, Serialize};

/// The PC's own key (not the license server's). Kept DPAPI-protected by the app.
pub struct DeviceKey(SigningKey);

impl DeviceKey {
    pub fn generate() -> Self {
        DeviceKey(SigningKey::generate(&mut rand::rngs::OsRng))
    }

    /// The secret as text, for storing (the app encrypts it before writing it anywhere).
    pub fn to_secret_text(&self) -> String {
        B64.encode(self.0.to_bytes())
    }

    pub fn from_secret_text(text: &str) -> Option<Self> {
        let bytes: [u8; 32] = B64.decode(text.trim()).ok()?.try_into().ok()?;
        Some(DeviceKey(SigningKey::from_bytes(&bytes)))
    }

    /// base64url of the 32-byte public key, as `/v1/agent/activate` expects it.
    pub fn public_text(&self) -> String {
        B64.encode(self.0.verifying_key().to_bytes())
    }

    /// base64url signature of exactly these bytes (the `X-Signature` header of a check-in).
    pub fn sign(&self, body: &[u8]) -> String {
        B64.encode(self.0.sign(body).to_bytes())
    }
}

#[derive(Serialize)]
struct ActivateBody<'a> {
    code: &'a str,
    device_code: &'a str,
    device_pubkey: &'a str,
    app_version: &'a str,
}

/// JSON body of `POST /v1/agent/activate`.
pub fn activate_body(code: &str, device_code: &str, key: &DeviceKey, app_version: &str) -> String {
    serde_json::to_string(&ActivateBody { code: code.trim(), device_code, device_pubkey: &key.public_text(), app_version }).expect("serialises")
}

#[derive(Serialize)]
struct CheckinBody<'a> {
    device_id: &'a str,
    ts: u64,
    app_version: &'a str,
}

/// Body bytes and `X-Signature` header of `POST /v1/agent/checkin`. `ts` must grow from one check-in to the next.
pub fn checkin_request(device_id: &str, ts: u64, app_version: &str, key: &DeviceKey) -> (Vec<u8>, String) {
    let body = serde_json::to_vec(&CheckinBody { device_id, ts, app_version }).expect("serialises");
    let sig = key.sign(&body);
    (body, sig)
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ActivateReply {
    pub device_id: String,
    pub license_id: String,
    pub token: String,
    pub server_time: u64,
    pub checkin_hours: u64,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct CheckinReply {
    /// active | revoked | moved | suspended | expired
    pub status: String,
    #[serde(default)]
    pub token: Option<String>,
    pub server_time: u64,
    pub checkin_hours: u64,
    #[serde(default)]
    pub min_app_version: String,
    #[serde(default)]
    pub message: Option<String>,
}

impl CheckinReply {
    /// The server says this PC must stop now (not just stop renewing).
    pub fn stop_now(&self) -> bool {
        matches!(self.status.as_str(), "revoked" | "moved")
    }
}

/// The `detail` of a server error reply (FastAPI's `{"detail": "..."}`), for showing the person.
pub fn error_detail(body: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct E {
        detail: serde_json::Value,
    }
    let e: E = serde_json::from_str(body).ok()?;
    Some(match e.detail {
        serde_json::Value::String(s) => s,
        other => other.to_string(),
    })
}

/// `lend` (when the license itself ends) from a token's payload, without checking the signature: for display only.
/// Online tokens carry it; their `exp` is just the next time the PC must have checked in.
pub fn license_end(token: &str) -> Option<u64> {
    let body = token.trim().strip_prefix(crate::token::PREFIX)?.split('.').next()?;
    let bytes = B64.decode(body).ok()?;
    #[derive(Deserialize)]
    struct L {
        #[serde(default)]
        lend: u64,
    }
    let l: L = serde_json::from_slice(&bytes).ok()?;
    (l.lend > 0).then_some(l.lend)
}

/// "1.4.10" vs "1.4.9": is `have` older than `need`? Empty `need` = no minimum. Non-numeric parts count as 0.
pub fn older_than(have: &str, need: &str) -> bool {
    if need.trim().is_empty() {
        return false;
    }
    let parts = |v: &str| v.trim().split('.').map(|p| p.trim().parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    let (a, b) = (parts(have), parts(need));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x < y;
        }
    }
    false
}

/// Seconds until the next check-in: every `hours`, spread by up to a tenth (`jitter_0_to_1`) so a whole floor of PCs
/// started at 9:00 does not hit the server in the same second.
pub fn next_checkin_secs(hours: u64, jitter_0_to_1: f64) -> u64 {
    let base = hours.clamp(1, 48) * 3600;
    base - (base as f64 * 0.1 * jitter_0_to_1.clamp(0.0, 1.0)) as u64
}

/// Waiting after a failed check-in (no internet, server down): 5 min, 10, 20, 40, then every hour.
pub fn retry_secs(failures: u32) -> u64 {
    (300u64 << failures.min(4)).min(3600)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};

    #[test]
    fn key_round_trips_and_signs_what_the_server_checks() {
        let k = DeviceKey::generate();
        let k2 = DeviceKey::from_secret_text(&k.to_secret_text()).unwrap();
        assert_eq!(k.public_text(), k2.public_text());
        let (body, sig) = checkin_request("dev-1", 1_700_000_000, "1.4.0", &k2);
        assert_eq!(String::from_utf8(body.clone()).unwrap(), r#"{"device_id":"dev-1","ts":1700000000,"app_version":"1.4.0"}"#);
        let pk: [u8; 32] = B64.decode(k.public_text()).unwrap().try_into().unwrap();
        let sig: [u8; 64] = B64.decode(sig).unwrap().try_into().unwrap();
        assert!(VerifyingKey::from_bytes(&pk).unwrap().verify(&body, &Signature::from_bytes(&sig)).is_ok());
        assert!(DeviceKey::from_secret_text("not a key").is_none());
    }

    #[test]
    fn activate_body_has_the_fields_the_server_reads() {
        let k = DeviceKey::generate();
        let v: serde_json::Value = serde_json::from_str(&activate_body(" ABCD-EFGH-JKLM ", "AAAA-BBBB", &k, "1.4.0")).unwrap();
        assert_eq!(v["code"], "ABCD-EFGH-JKLM");
        assert_eq!(v["device_code"], "AAAA-BBBB");
        assert_eq!(v["device_pubkey"], k.public_text());
    }

    #[test]
    fn replies_parse() {
        let r: CheckinReply = serde_json::from_str(r#"{"status":"active","token":"CLNAI1.x.y","server_time":5,"checkin_hours":6,"min_app_version":"","message":"hi"}"#).unwrap();
        assert!(!r.stop_now() && r.token.is_some() && r.message.as_deref() == Some("hi"));
        let r: CheckinReply = serde_json::from_str(r#"{"status":"revoked","server_time":5,"checkin_hours":6,"min_app_version":""}"#).unwrap();
        assert!(r.stop_now() && r.token.is_none());
        assert_eq!(error_detail(r#"{"detail":"That activation code is not valid"}"#).as_deref(), Some("That activation code is not valid"));
        assert_eq!(error_detail("<html>"), None);
    }

    #[test]
    fn license_end_is_read_from_the_payload() {
        let with = format!("CLNAI1.{}.sig", B64.encode(br#"{"exp":10,"lend":99}"#));
        let without = format!("CLNAI1.{}.sig", B64.encode(br#"{"exp":10}"#));
        assert_eq!(license_end(&with), Some(99));
        assert_eq!(license_end(&without), None);
        assert_eq!(license_end("garbage"), None);
    }

    #[test]
    fn versions_compare_by_number() {
        assert!(older_than("1.4.9", "1.4.10"));
        assert!(!older_than("1.4.10", "1.4.9"));
        assert!(!older_than("1.4", "1.4.0"));
        assert!(older_than("1.4", "1.4.1"));
        assert!(!older_than("0.1", ""));
    }

    #[test]
    fn timing() {
        assert_eq!(next_checkin_secs(6, 0.0), 6 * 3600);
        assert!(next_checkin_secs(6, 1.0) >= 6 * 3600 * 9 / 10);
        assert_eq!(retry_secs(0), 300);
        assert_eq!(retry_secs(2), 1200);
        assert_eq!(retry_secs(10), 3600);
    }
}
