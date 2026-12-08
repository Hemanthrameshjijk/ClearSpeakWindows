//! The admin's policy for this PC's person: which features are off, locked on or the agent's choice, and the link's
//! settings (recording, uploads, outbox size...).
//!
//! ```text
//! CLNPOL1.<base64url(json)>.<base64url(signature)>
//! ```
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
    /// The live transcript on this PC: "on" / "off" (locked) or "agent" (the agent's own switch). `None` from a
    /// server older than these rules (which also means its `settings_password: false` is only its old default).
    pub transcription: Option<String>,
    /// Recording calls on this PC at all: "on" / "off" (locked) or "agent" (the agent's own switch). `recording`
    /// above only decides whether the recordings are sent to the server.
    pub call_recording: Option<String>,
    /// The admin's own password for the full window ("pbkdf2-sha256$<iter>$<salt>$<hash>"); empty = the built-in one.
    pub settings_password_hash: String,
    /// The speaker (call audio) side, each "on" / "off" (locked) or "agent" (the agent's own switch); `None` from a
    /// server older than these rules. `call_audio` is the whole speaker path; the others are its stages and the
    /// hearing protection.
    pub call_audio: Option<String>,
    pub speaker_noise: Option<String>,
    pub speaker_bvc: Option<String>,
    pub speaker_studio: Option<String>,
    pub echo_cancel: Option<String>,
    pub shock_guard: Option<String>,
    pub exposure_meter: Option<String>,
    /// What a recorded call keeps: "both" (default), "agent" or "caller".
    pub record_sides: String,
    /// How calls are found for recording: "agent" (the agent's choice, default), "screen", "voice", "api", "eyebeam".
    pub record_method: String,
    /// Days recordings and transcripts stay on the PC; 0 = the PC's own setting.
    pub keep_days: u32,
    /// Filling the call form after a call: "on" / "off" (locked) or "agent" (the agent's own switch); `None` from a
    /// server older than this rule.
    pub call_form: Option<String>,
    /// The admin's call form questions (`[{"key","label","type","options","description"}]`); `None` or empty = the
    /// PC's own `call_form.json` or the built-in form.
    pub call_form_fields: Option<serde_json::Value>,
    /// Send each call's filled form to the Admin Server (shown on the call's page there). Off unless the admin says.
    pub form_upload: bool,
}

impl Default for PolicySettings {
    fn default() -> Self {
        PolicySettings {
            // The full window has always asked for the admin password: only a policy that says so opens it freely.
            settings_password: true,
            can_quit: true,
            preshift: "optional".into(),
            recording: "never".into(),
            transcript_upload: false,
            log_upload: true,
            outbox_mb: 50,
            recording_disk_mb: 2048,
            update_ring: String::new(),
            show_listen_notice: true,
            transcription: None,
            call_recording: None,
            settings_password_hash: String::new(),
            call_audio: None,
            speaker_noise: None,
            speaker_bvc: None,
            speaker_studio: None,
            echo_cancel: None,
            shock_guard: None,
            exposure_meter: None,
            record_sides: "both".into(),
            record_method: "agent".into(),
            keep_days: 0,
            call_form: None,
            call_form_fields: None,
            form_upload: false,
        }
    }
}

impl PolicySettings {
    pub fn records(&self) -> bool {
        !self.recording.is_empty() && self.recording != "never"
    }

    /// The full window opens without a password. Only a server that knows these rules may say so: an older one sent
    /// `settings_password: false` as its default although the app always asked for the password.
    pub fn no_password(&self) -> bool {
        !self.settings_password && self.transcription.is_some()
    }

    /// The recorder's sides (`call_recorder::SIDES_*`). Pure.
    pub fn sides(&self) -> u8 {
        match self.record_sides.as_str() {
            "agent" => crate::call_recorder::SIDES_AGENT,
            "caller" => crate::call_recorder::SIDES_CALLER,
            _ => crate::call_recorder::SIDES_BOTH,
        }
    }

    /// The method the admin sets (`call_session::METHOD_*`), or `None` for the agent's own choice. Pure.
    pub fn method(&self) -> Option<u8> {
        use crate::call_session::{METHOD_API, METHOD_EYEBEAM, METHOD_SCREEN, METHOD_VOICE};
        match self.record_method.as_str() {
            "screen" => Some(METHOD_SCREEN),
            "voice" => Some(METHOD_VOICE),
            "api" => Some(METHOD_API),
            "eyebeam" => Some(METHOD_EYEBEAM),
            _ => None,
        }
    }

    /// Days to keep recordings and transcripts: the admin's, else `own` (the PC's setting). Pure.
    pub fn keep_days_or(&self, own: u32) -> u32 {
        if self.keep_days > 0 { self.keep_days } else { own }
    }
}

fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(k.map(|b| b ^ 0x36));
    for p in parts {
        inner.update(p);
    }
    let mut outer = Sha256::new();
    outer.update(k.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// PBKDF2-HMAC-SHA256 with one 32-byte block (what Python's `hashlib.pbkdf2_hmac("sha256", ..., dklen=32)` gives).
fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut u = hmac_sha256(password, &[salt, &1u32.to_be_bytes()]);
    let mut out = u;
    for _ in 1..iterations {
        u = hmac_sha256(password, &[&u]);
        for (o, x) in out.iter_mut().zip(u.iter()) {
            *o ^= x;
        }
    }
    out
}

/// Checks `input` against the admin's password hash from the policy ("pbkdf2-sha256$<iter>$<salt>$<hash>", base64url
/// without padding). `None` when `hash` is not in that form (then the built-in password applies). Pure.
pub fn password_matches(hash: &str, input: &str) -> Option<bool> {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let mut it = hash.split('$');
    if it.next()? != "pbkdf2-sha256" {
        return None;
    }
    let iterations: u32 = it.next()?.parse().ok().filter(|n| (1_000..=2_000_000).contains(n))?;
    let salt = b64.decode(it.next()?).ok()?;
    let want = b64.decode(it.next()?).ok().filter(|h| h.len() == 32)?;
    if it.next().is_some() || salt.is_empty() {
        return None;
    }
    let got = pbkdf2_sha256(input.as_bytes(), &salt, iterations);
    // Constant-time compare.
    Some(got.iter().zip(want.iter()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0)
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

fn lock(v: &Option<String>) -> Mode {
    mode_of(v.as_deref().unwrap_or("agent"))
}

impl Policy {
    pub fn rules(&self) -> Rules {
        let m = |k: &str| self.features.get(k).map_or(Mode::Agent, |r| mode_of(&r.mode));
        Rules {
            nc: m("nc"),
            bvc: m("bvc"),
            accent: m("accent"),
            transcript: mode_of(self.settings.transcription.as_deref().unwrap_or("agent")),
            record: mode_of(self.settings.call_recording.as_deref().unwrap_or("agent")),
            call_audio: lock(&self.settings.call_audio),
            speaker_noise: lock(&self.settings.speaker_noise),
            speaker_bvc: lock(&self.settings.speaker_bvc),
            speaker_studio: lock(&self.settings.speaker_studio),
            echo_cancel: lock(&self.settings.echo_cancel),
            shock_guard: lock(&self.settings.shock_guard),
            exposure_meter: lock(&self.settings.exposure_meter),
            call_form: lock(&self.settings.call_form),
        }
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

/// Goes up each time a new policy is saved here, so the license gate applies it at once instead of at its next pass.
static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn generation() -> u64 {
    GENERATION.load(std::sync::atomic::Ordering::Relaxed)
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
            GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let r = p.rules();
            crate::log_info!(
                "[server] policy version {} in force: noise {:?}, voices {:?}, accent {:?}, transcript {:?}, recording {:?}",
                p.ver,
                r.nc,
                r.bvc,
                r.accent,
                r.transcript,
                r.record
            );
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
        assert_eq!(p.rules(), Rules { nc: Mode::Agent, bvc: Mode::On, accent: Mode::Off, ..Default::default() });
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
    fn pbkdf2_matches_the_rfc_vector_and_python() {
        let want = "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a";
        let got: String = pbkdf2_sha256(b"password", b"salt", 4096).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(got, want);
        // Made by hashlib.pbkdf2_hmac, as the Admin Server stores it.
        let h = "pbkdf2-sha256$1000$MDEyMzQ1Njc4OWFiY2RlZg$DLVY3VnF6r-cnIydSdx5k1tkmszjc6t87lXSR7APuz4";
        assert_eq!(password_matches(h, "Shift-Lead#2026"), Some(true));
        assert_eq!(password_matches(h, "shift-lead#2026"), Some(false));
        assert_eq!(password_matches(h, ""), Some(false));
        assert_eq!(password_matches("", "x"), None, "no hash: the built-in password applies");
        assert_eq!(password_matches("sha1$1000$a$b", "x"), None);
        assert_eq!(password_matches("pbkdf2-sha256$10$MDEy$DLVY", "x"), None, "too few rounds or a short hash is refused");
    }

    #[test]
    fn transcript_and_recording_rules_come_from_the_settings() {
        let body = r#"{"v":1,"org":"org1","uid":"u1","dev":"dev1","ver":3,"features":{},"settings":{"transcription":"off","call_recording":"on"}}"#;
        let p = verify(&license::token::sign_bytes(PREFIX, body.as_bytes(), &SECRET), &anchor()).unwrap();
        let r = p.rules();
        assert_eq!((r.transcript, r.record), (Mode::Off, Mode::On));
        assert!(p.settings.settings_password && !p.settings.no_password(), "a policy without the field keeps the password");
        let open = r#"{"v":1,"org":"org1","uid":"u1","dev":"dev1","ver":4,"settings":{"settings_password":false,"transcription":"agent"}}"#;
        assert!(verify(&license::token::sign_bytes(PREFIX, open.as_bytes(), &SECRET), &anchor()).unwrap().settings.no_password());
        let old = r#"{"v":1,"org":"org1","uid":"u1","dev":"dev1","ver":5,"settings":{"settings_password":false}}"#;
        let old = verify(&license::token::sign_bytes(PREFIX, old.as_bytes(), &SECRET), &anchor()).unwrap();
        assert!(!old.settings.no_password(), "an older server's default does not open the window");
        let none = verify(&make(1, "dev1", "{}", &SECRET), &anchor()).unwrap().rules();
        assert_eq!((none.transcript, none.record), (Mode::Agent, Mode::Agent), "older servers: the agent's choice");
    }

    #[test]
    fn the_call_form_comes_from_the_policy() {
        let body = r#"{"v":1,"org":"org1","uid":"u1","dev":"dev1","ver":3,"settings":{"call_form":"off","call_form_fields":[{"key":"cb","label":"Callback","type":"phone"}]}}"#;
        let p = verify(&license::token::sign_bytes(PREFIX, body.as_bytes(), &SECRET), &anchor()).unwrap();
        assert_eq!(p.rules().call_form, Mode::Off);
        let f = crate::call_form::parse_fields(p.settings.call_form_fields.as_ref().unwrap()).unwrap();
        assert_eq!((f[0].key.as_str(), f[0].kind), ("cb", crate::call_form::Kind::Phone));
        let none = verify(&make(1, "dev1", "{}", &SECRET), &anchor()).unwrap();
        assert_eq!((none.rules().call_form, none.settings.call_form_fields), (Mode::Agent, None), "older servers: as today");
    }

    #[test]
    fn speaker_and_recording_rules_come_from_the_settings() {
        let body = r#"{"v":1,"org":"org1","uid":"u1","dev":"dev1","ver":3,"settings":{"call_audio":"on","speaker_noise":"off","speaker_bvc":"agent","shock_guard":"on","exposure_meter":"off","echo_cancel":"on","speaker_studio":"off","record_sides":"agent","record_method":"screen","keep_days":14}}"#;
        let p = verify(&license::token::sign_bytes(PREFIX, body.as_bytes(), &SECRET), &anchor()).unwrap();
        let r = p.rules();
        assert_eq!((r.call_audio, r.speaker_noise, r.speaker_bvc), (Mode::On, Mode::Off, Mode::Agent));
        assert_eq!((r.shock_guard, r.exposure_meter, r.echo_cancel, r.speaker_studio), (Mode::On, Mode::Off, Mode::On, Mode::Off));
        assert_eq!(p.settings.sides(), crate::call_recorder::SIDES_AGENT);
        assert_eq!(p.settings.method(), Some(crate::call_session::METHOD_SCREEN));
        assert_eq!((p.settings.keep_days_or(30), p.settings.keep_days_or(0)), (14, 14));
        let none = verify(&make(1, "dev1", "{}", &SECRET), &anchor()).unwrap();
        let r = none.rules();
        assert_eq!((r.call_audio, r.speaker_noise, r.shock_guard), (Mode::Agent, Mode::Agent, Mode::Agent), "older servers: as today");
        assert_eq!((none.settings.sides(), none.settings.method(), none.settings.keep_days_or(30)), (crate::call_recorder::SIDES_BOTH, None, 30));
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
