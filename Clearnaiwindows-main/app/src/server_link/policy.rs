//! The admin's policy for this PC's person: which features are off, locked on or the agent's choice, and the link's
//! settings (recording, uploads, outbox size...).
//!
//!     CLNPOL1.<base64url(json)>.<base64url(signature)>
//!
//! Signed by the key that signs this PC's license tokens (the last key of the token's `oc` chain, or the root key), so
//! an edited `policy.json` cannot unlock anything: it is checked again every time it is read. Its `org` and `uid` must
//! be the token's and `dev` this PC's device id; the highest `ver` wins. No valid policy = today's behaviour.

use crate::license_gate::{Mode, Rules};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const PREFIX: &str = "CLNPOL1.";
const FILE: &str = "policy.json";

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct FeatureRule {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub default: Option<bool>,
}

/// The link's settings. Missing fields take the contract's defaults (the same as having no policy).
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct PolicySettings {
    pub settings_password: bool,
    pub can_quit: bool,
    pub preshift: String,
    /// "never" or anything else (record and upload).
    pub recording: String,
    pub transcript_upload: bool,
    pub log_upload: bool,
    pub outbox_mb: u64,
    pub recording_disk_mb: u64,
    pub update_ring: String,
    pub show_listen_notice: bool,
}

impl Default for PolicySettings {
    fn default() -> Self {
        PolicySettings {
            settings_password: false,
            can_quit: true,
            preshift: "optional".into(),
            recording: "never".into(),
            transcript_upload: false,
            log_upload: true,
            outbox_mb: 50,
            recording_disk_mb: 2048,
            update_ring: String::new(),
            show_listen_notice: true,
        }
    }
}

impl PolicySettings {
    pub fn records(&self) -> bool {
        !self.recording.is_empty() && self.recording != "never"
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Policy {
    pub v: u32,
    #[serde(default)]
    pub org: String,
    #[serde(default)]
    pub uid: String,
    #[serde(default)]
    pub dev: String,
    pub ver: u64,
    #[serde(default)]
    pub iat: u64,
    #[serde(default)]
    pub features: BTreeMap<String, FeatureRule>,
    #[serde(default)]
    pub settings: PolicySettings,
}

pub fn mode_of(text: &str) -> Mode {
    match text {
        "on" => Mode::On,
        "off" => Mode::Off,
        // "agent", or a mode this version does not know: the agent's choice, as without a policy.
        _ => Mode::Agent,
    }
}

impl Policy {
    pub fn rules(&self) -> Rules {
        let m = |k: &str| self.features.get(k).map_or(Mode::Agent, |r| mode_of(&r.mode));
        Rules { nc: m("nc"), bvc: m("bvc"), accent: m("accent") }
    }
}

/// The `default` of each feature the agent switches (mode `agent`), for a PC that has no switch state of its own yet.
/// Pure.
pub fn defaults(p: &Policy) -> Vec<(String, bool)> {
    p.features
        .iter()
        .filter(|(k, r)| matches!(k.as_str(), "nc" | "bvc" | "accent") && mode_of(&r.mode) == Mode::Agent)
        .filter_map(|(k, r)| r.default.map(|d| (k.clone(), d)))
        .collect()
}

const DEFAULTS_DONE: &str = "policy_defaults_done";

/// The feature defaults to apply, once per PC: the first time a policy is in force here (the first run after
/// enrolment), before the agent has switched anything under it. `None` afterwards, and without a policy.
pub fn take_first_defaults() -> Option<Vec<(String, bool)>> {
    let marker = super::local_file(DEFAULTS_DONE)?;
    if marker.exists() {
        return None;
    }
    let p = current()?;
    let _ = super::write_atomic(&marker, p.ver.to_string().as_bytes());
    Some(defaults(&p))
}

/// What the policy is checked against: the key that signed the current license token, and who that token is for.
#[derive(Debug, Clone, PartialEq)]
pub struct Anchor {
    pub key: [u8; 32],
    pub org: String,
    pub uid: String,
    pub dev: String,
}

impl Anchor {
    /// From the license token the gate uses now and this PC's device id. `None` without a genuine token.
    pub fn from_token(token: &str, device_id: &str) -> Option<Anchor> {
        let (key, p) = license::token::signing_key(token, &crate::license_key::PUBLIC_KEY).ok()?;
        Some(Anchor { key, org: p.org, uid: p.uid, dev: device_id.to_string() })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Rejected {
    BadSignature,
    Malformed,
    /// For another organisation, person or PC.
    NotForThisPc,
    /// Not newer than the one already held.
    Older,
}

/// Checks a policy text against `anchor`. Pure.
pub fn verify(text: &str, anchor: &Anchor) -> Result<Policy, Rejected> {
    let body = license::token::open_signed(text, PREFIX, &anchor.key).ok_or(Rejected::BadSignature)?;
    let p: Policy = serde_json::from_slice(&body).map_err(|_| Rejected::Malformed)?;
    if p.v != 1 {
        return Err(Rejected::Malformed);
    }
    if p.org != anchor.org || p.uid != anchor.uid || p.dev != anchor.dev {
        return Err(Rejected::NotForThisPc);
    }
    Ok(p)
}

/// `new` replaces `held` only when it verifies and its `ver` is higher. Pure.
pub fn choose(held: Option<&Policy>, new: &str, anchor: &Anchor) -> Result<Policy, Rejected> {
    let p = verify(new, anchor)?;
    match held {
        Some(h) if h.ver >= p.ver => Err(Rejected::Older),
        _ => Ok(p),
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Stored {
    policy: String,
}

fn stored_text() -> Option<String> {
    let p = super::local_file(FILE)?;
    let s: Stored = serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()?;
    Some(s.policy)
}

/// The anchor for this PC now: the token the license gate checks and the device id from activation.
pub fn anchor_now() -> Option<Anchor> {
    let st = crate::online_license::load();
    if !st.activated() {
        return None;
    }
    let settings = crate::settings::load();
    let devices = crate::device_id::texts();
    let token = crate::license_gate::current_token(&settings, &devices, super::now_secs());
    Anchor::from_token(&token, &st.device_id)
}

/// The stored policy, if it still holds for `anchor`.
pub fn current_for(anchor: &Anchor) -> Option<Policy> {
    verify(&stored_text()?, anchor).ok()
}

/// The stored policy for this PC now (re-checked on every read). `None` = today's behaviour.
pub fn current() -> Option<Policy> {
    current_for(&anchor_now()?)
}

/// The link's settings now (the contract's defaults without a policy).
pub fn settings() -> PolicySettings {
    current().map(|p| p.settings).unwrap_or_default()
}

/// Takes a policy from the server: kept when it verifies and is newer than the one held. Returns its `ver`.
pub fn accept(text: &str) -> Option<u64> {
    let anchor = anchor_now()?;
    let held = current_for(&anchor);
    match choose(held.as_ref(), text, &anchor) {
        Ok(p) => {
            let path = super::local_file(FILE)?;
            let json = serde_json::to_vec(&Stored { policy: text.trim().to_string() }).ok()?;
            if let Err(e) = super::write_atomic(&path, &json) {
                crate::log_error!("[server] could not save the policy: {e}");
                return None;
            }
            let r = p.rules();
            crate::log_info!("[server] policy version {} in force: noise {:?}, voices {:?}, accent {:?}", p.ver, r.nc, r.bvc, r.accent);
            Some(p.ver)
        }
        Err(Rejected::Older) => held.map(|h| h.ver),
        Err(e) => {
            crate::log_info!("[server] policy not used: {e:?}");
            None
        }
    }
}

/// `POST /v2/agent/policy` and keep the answer if it is good.
pub fn fetch(client: &super::client::Client) -> Result<Option<u64>, super::client::CallError> {
    #[derive(Deserialize)]
    struct Reply {
        policy: String,
    }
    let r: Reply = client.post("/v2/agent/policy", &serde_json::json!({}))?;
    Ok(accept(&r.policy))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub const SECRET: [u8; 32] = [7u8; 32];

    pub fn anchor() -> Anchor {
        Anchor { key: license::token::public_key_of(&SECRET), org: "org1".into(), uid: "u1".into(), dev: "dev1".into() }
    }

    pub fn make(ver: u64, dev: &str, features: &str, secret: &[u8; 32]) -> String {
        let body = format!(
            r#"{{"v":1,"org":"org1","uid":"u1","dev":"{dev}","ver":{ver},"iat":1796000000,"features":{features},"settings":{{"recording":"always","outbox_mb":10}}}}"#
        );
        license::token::sign_bytes(PREFIX, body.as_bytes(), secret)
    }

    #[test]
    fn a_good_policy_verifies_and_reads() {
        let t = make(17, "dev1", r#"{"nc":{"mode":"agent","default":true},"bvc":{"mode":"on"},"accent":{"mode":"off"}}"#, &SECRET);
        let p = verify(&t, &anchor()).unwrap();
        assert_eq!(p.ver, 17);
        assert_eq!(p.rules(), Rules { nc: Mode::Agent, bvc: Mode::On, accent: Mode::Off });
        assert_eq!(p.features["nc"].default, Some(true));
        assert!(p.settings.records());
        assert_eq!(p.settings.outbox_mb, 10);
        assert!(p.settings.log_upload && p.settings.show_listen_notice, "missing settings take the defaults");
    }

    #[test]
    fn a_policy_signed_by_another_key_is_refused() {
        let t = make(17, "dev1", "{}", &[8u8; 32]);
        assert_eq!(verify(&t, &anchor()), Err(Rejected::BadSignature));
        assert_eq!(verify("CLNPOL1.garbage", &anchor()), Err(Rejected::BadSignature));
        // Edited after signing: the signature no longer matches.
        let good = make(17, "dev1", r#"{"accent":{"mode":"off"}}"#, &SECRET);
        let edited = good.replacen('.', ".x", 1);
        assert!(verify(&edited, &anchor()).is_err());
    }

    #[test]
    fn a_policy_for_another_pc_or_person_is_refused() {
        assert_eq!(verify(&make(17, "dev2", "{}", &SECRET), &anchor()), Err(Rejected::NotForThisPc));
        let mut other = anchor();
        other.uid = "u2".into();
        assert_eq!(verify(&make(17, "dev1", "{}", &SECRET), &other), Err(Rejected::NotForThisPc));
    }

    #[test]
    fn only_a_higher_version_replaces_the_one_held() {
        let a = anchor();
        let held = verify(&make(17, "dev1", "{}", &SECRET), &a).unwrap();
        assert_eq!(choose(Some(&held), &make(16, "dev1", "{}", &SECRET), &a), Err(Rejected::Older));
        assert_eq!(choose(Some(&held), &make(17, "dev1", "{}", &SECRET), &a), Err(Rejected::Older));
        assert_eq!(choose(Some(&held), &make(18, "dev1", "{}", &SECRET), &a).unwrap().ver, 18);
        assert_eq!(choose(None, &make(1, "dev1", "{}", &SECRET), &a).unwrap().ver, 1);
    }

    #[test]
    fn defaults_only_for_the_agents_own_switches() {
        let t = make(
            1,
            "dev1",
            r#"{"nc":{"mode":"agent","default":true},"bvc":{"mode":"on","default":false},"accent":{"mode":"agent","default":false},"x":{"mode":"agent","default":true}}"#,
            &SECRET,
        );
        let p = verify(&t, &anchor()).unwrap();
        assert_eq!(defaults(&p), vec![("accent".to_string(), false), ("nc".to_string(), true)]);
        let none = verify(&make(1, "dev1", r#"{"nc":{"mode":"agent"}}"#, &SECRET), &anchor()).unwrap();
        assert!(defaults(&none).is_empty(), "no default given: nothing changes");
        assert!(PolicySettings::default().can_quit && PolicySettings::default().preshift == "optional");
    }

    #[test]
    fn unknown_modes_are_the_agents_choice() {
        assert_eq!(mode_of("on"), Mode::On);
        assert_eq!(mode_of("off"), Mode::Off);
        assert_eq!(mode_of("agent"), Mode::Agent);
        assert_eq!(mode_of("later"), Mode::Agent);
        assert!(!PolicySettings::default().records(), "no policy: nothing is recorded for the server");
    }
}
