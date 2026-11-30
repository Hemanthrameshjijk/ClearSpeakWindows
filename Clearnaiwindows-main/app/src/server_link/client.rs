//! A signed-request client for this PC: its device id and key (from activation or enrolment, `online.json`) and the
//! server address. Every call is blocking: use it from the link's own threads only.

use license::online::DeviceKey;
use serde::de::DeserializeOwned;

/// Why a call did not work.
#[derive(Debug, Clone, PartialEq)]
pub enum CallError {
    /// No answer (no network, server down, proxy): try again later.
    Offline(String),
    /// The server answered with an error status (and its `detail`).
    Http(u32, String),
    /// An answer the app does not understand.
    BadAnswer,
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::Offline(e) => write!(f, "server not reachable ({e})"),
            CallError::Http(code, d) if d.is_empty() => write!(f, "HTTP {code}"),
            CallError::Http(code, d) => write!(f, "HTTP {code}: {d}"),
            CallError::BadAnswer => write!(f, "unreadable answer"),
        }
    }
}

pub struct Client {
    base: String,
    device_id: String,
    key: DeviceKey,
}

impl Client {
    /// This PC's client, when it has a server address and a device (activated or enrolled).
    pub fn load() -> Option<Client> {
        let st = crate::online_license::load();
        if !st.activated() {
            return None;
        }
        let base = crate::online_license::server_url();
        if base.is_empty() || crate::online_license::check_url(&base).is_err() {
            return None;
        }
        let key = DeviceKey::from_secret_text(&crate::dpapi::unprotect(&st.key))?;
        Some(Client { base, device_id: st.device_id, key })
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// One signed request; the answer's bytes go to `sink` (at most `max`). Ok = the HTTP status.
    pub fn send(
        &self,
        method: &str,
        path_and_query: &str,
        body: &[u8],
        content_type: &str,
        sink: &mut dyn std::io::Write,
        max: usize,
    ) -> Result<u32, CallError> {
        let url = format!("{}{path_and_query}", self.base);
        // Signed exactly as sent: a server address with a path ("https://host/cs") is part of it.
        let (_, _, _, sent_path) = crate::vicidial::split_url(&url).map_err(CallError::Offline)?;
        let ts = super::sign::next_timestamp(super::now_ms());
        let h = super::sign::headers(&self.key, &self.device_id, method, &sent_path, ts, body);
        let refs: Vec<(&str, &str)> = h.iter().map(|(k, v)| (*k, v.as_str())).collect();
        crate::online_license::http::send(method, &url, body, content_type, &refs, sink, max).map_err(CallError::Offline)
    }

    /// A signed POST of `body` (any content type) whose answer is JSON.
    pub fn post_raw<T: DeserializeOwned>(&self, path_and_query: &str, body: &[u8], content_type: &str) -> Result<T, CallError> {
        let mut out = Vec::new();
        let code = self.send("POST", path_and_query, body, content_type, &mut out, crate::online_license::http::MAX_TEXT)?;
        parse_answer(code, &out)
    }

    /// A signed JSON POST.
    pub fn post<T: DeserializeOwned>(&self, path_and_query: &str, body: &serde_json::Value) -> Result<T, CallError> {
        let bytes = serde_json::to_vec(body).map_err(|_| CallError::BadAnswer)?;
        self.post_raw(path_and_query, &bytes, "application/json")
    }
}

/// 2xx with JSON = the answer; anything else = the error with the server's `detail`.
pub fn parse_answer<T: DeserializeOwned>(code: u32, body: &[u8]) -> Result<T, CallError> {
    if !(200..300).contains(&code) {
        let detail = license::online::error_detail(&String::from_utf8_lossy(body)).unwrap_or_default();
        return Err(CallError::Http(code, detail));
    }
    serde_json::from_slice(body).map_err(|_| CallError::BadAnswer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_and_errors() {
        let ok: serde_json::Value = parse_answer(200, br#"{"stored":true}"#).unwrap();
        assert_eq!(ok["stored"], true);
        assert_eq!(parse_answer::<serde_json::Value>(401, br#"{"detail":"unknown device"}"#), Err(CallError::Http(401, "unknown device".into())));
        assert_eq!(parse_answer::<serde_json::Value>(200, b"<html>"), Err(CallError::BadAnswer));
    }
}
