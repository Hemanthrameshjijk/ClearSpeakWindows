//! Enrolment: a PC the installer set up with an enrolment token (`agent.json`) gets its license by itself at the
//! engine's first start, with no per-agent code: `POST /v2/agent/enrol` (not signed; the token is the secret).
//! The answer is the same as an activation's and is stored the same way (`online_license::store_activation`).

use license::online::{ActivateReply, DeviceKey};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Serialize)]
pub struct EnrolBody<'a> {
    pub enroll_token: &'a str,
    pub device_code: &'a str,
    pub device_pubkey: &'a str,
    pub app_version: &'a str,
    pub hostname: &'a str,
    pub windows_user: &'a str,
    pub user_name: &'a str,
    pub user_email: &'a str,
    /// The person chosen in the installer ("" = let the server decide from the Windows login / email / name).
    pub person_name: &'a str,
}

#[derive(Deserialize)]
struct EnrolReply {
    #[serde(flatten)]
    activation: ActivateReply,
    #[serde(default)]
    policy: String,
}

/// `DOMAIN\user` of the person signed in to Windows ("" when unknown).
pub fn windows_user() -> String {
    let user = std::env::var("USERNAME").unwrap_or_default();
    let domain = std::env::var("USERDOMAIN").unwrap_or_default();
    join_user(&domain, &user)
}

pub fn join_user(domain: &str, user: &str) -> String {
    match (domain.trim(), user.trim()) {
        (_, "") => String::new(),
        ("", u) => u.to_string(),
        (d, u) => format!("{d}\\{u}"),
    }
}

pub fn hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

/// Waiting after a failed try: 30 s, 1, 2, 4, 8 min, then every 15 min.
pub fn retry_secs(failures: u32) -> u64 {
    (30u64 << failures.min(5)).min(900)
}

enum Outcome {
    Done,
    /// The server said no (bad or used-up token): no point asking again soon.
    Refused(String),
    TryLater(String),
}

fn try_once(url: &str, token: &str, person: &str) -> Outcome {
    let Some(device_code) = crate::device_id::code() else { return Outcome::TryLater("still reading this PC's details".into()) };
    let settings = crate::settings::load();
    let key = DeviceKey::generate();
    let win_user = windows_user();
    let user_name = if settings.user_name.trim().is_empty() { std::env::var("USERNAME").unwrap_or_default() } else { settings.user_name.clone() };
    let body = EnrolBody {
        enroll_token: token,
        device_code: &device_code,
        device_pubkey: &key.public_text(),
        app_version: crate::online_license::APP_VERSION,
        hostname: &hostname(),
        windows_user: &win_user,
        user_name: &user_name,
        user_email: settings.user_email.trim(),
        person_name: person,
    };
    let Ok(bytes) = serde_json::to_vec(&body) else { return Outcome::TryLater("could not build the request".into()) };
    let (status, text) = match crate::online_license::http::post(&format!("{url}/v2/agent/enrol"), &bytes, &[]) {
        Ok(r) => r,
        Err(e) => return Outcome::TryLater(e),
    };
    if status != 200 {
        let detail = license::online::error_detail(&text).unwrap_or_else(|| format!("HTTP {status}"));
        return if (400..500).contains(&status) && status != 408 && status != 429 { Outcome::Refused(detail) } else { Outcome::TryLater(detail) };
    }
    let Ok(r) = serde_json::from_str::<EnrolReply>(&text) else { return Outcome::TryLater("unreadable answer".into()) };
    let policy = r.policy;
    match crate::online_license::store_activation(url.to_string(), r.activation, &key) {
        Ok(_) => {
            if !policy.is_empty() {
                super::policy::accept(&policy);
            }
            Outcome::Done
        }
        Err(e) => Outcome::Refused(e),
    }
}

/// At engine start: when `agent.json` has a server and an enrolment token and this PC has no device yet, enrol it,
/// retrying while the server cannot be reached. Does nothing (and starts no thread) otherwise.
pub fn spawn_if_needed() {
    let Some(cfg) = super::agent::load() else { return };
    if cfg.server_url.is_empty() || cfg.enroll_token.is_empty() || crate::online_license::load().activated() {
        return;
    }
    let _ = std::thread::Builder::new().name("clearspeak-enrol".into()).spawn(move || {
        if let Err(e) = crate::online_license::check_url(&cfg.server_url) {
            crate::log_info!("[server] enrolment skipped: {e}");
            return;
        }
        let mut failures = 0u32;
        loop {
            if crate::online_license::load().activated() {
                return; // activated by hand meanwhile
            }
            match try_once(&cfg.server_url, &cfg.enroll_token, &cfg.person_name) {
                Outcome::Done => {
                    crate::log_info!("[server] this PC is enrolled with the Admin Server");
                    return;
                }
                Outcome::Refused(e) => {
                    crate::log_info!("[server] enrolment refused: {e}; trying again in 6 h");
                    std::thread::sleep(Duration::from_secs(6 * 3600));
                }
                Outcome::TryLater(e) => {
                    let wait = retry_secs(failures);
                    failures += 1;
                    crate::log_info!("[server] enrolment did not get through ({e}); retry in {wait} s");
                    std::thread::sleep(Duration::from_secs(wait));
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_has_the_contract_fields() {
        let b = EnrolBody {
            enroll_token: "CSE1-x",
            device_code: "AAAA",
            device_pubkey: "pk",
            app_version: "1.4.0",
            hostname: "PC-0042",
            windows_user: "ACME\\ravi",
            user_name: "Ravi Kumar",
            user_email: "",
            person_name: "Ravi Kumar",
        };
        let v: serde_json::Value = serde_json::to_value(&b).unwrap();
        for k in ["enroll_token", "device_code", "device_pubkey", "app_version", "hostname", "windows_user", "user_name", "user_email", "person_name"] {
            assert!(v.get(k).is_some(), "{k}");
        }
        assert_eq!(v["windows_user"], "ACME\\ravi");
    }

    #[test]
    fn reply_is_an_activation_plus_policy() {
        let r: EnrolReply = serde_json::from_str(
            r#"{"device_id":"d","license_id":"l","token":"CLNAI1.a.b","server_time":1,"checkin_hours":6,"license_end":9,"policy":"CLNPOL1.x.y"}"#,
        )
        .unwrap();
        assert_eq!(r.activation.device_id, "d");
        assert_eq!(r.policy, "CLNPOL1.x.y");
    }

    #[test]
    fn user_and_backoff() {
        assert_eq!(join_user("ACME", "ravi"), "ACME\\ravi");
        assert_eq!(join_user("", "ravi"), "ravi");
        assert_eq!(join_user("ACME", ""), "");
        assert_eq!(retry_secs(0), 30);
        assert_eq!(retry_secs(3), 240);
        assert_eq!(retry_secs(20), 900);
    }
}
