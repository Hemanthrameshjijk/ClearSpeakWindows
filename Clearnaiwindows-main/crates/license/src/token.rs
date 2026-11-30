//! Token v1: `CLNAI1.<base64url payload>.<base64url signature>`. The signature covers the exact payload bytes carried in
//! the token, so no JSON canonicalisation is needed. Twin of the license server's `licsrv/tokens.py`; the shared
//! `tests/vectors.json` keeps both in agreement.

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::device;

pub const PREFIX: &str = "CLNAI1.";
/// A token issued "tomorrow" by a PC whose clock is a day off still works.
const SKEW_SECS: u64 = 86_400;

/// What a valid token says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Payload {
    pub v: u32,
    pub lid: String,
    pub org: String,
    pub uid: String,
    pub name: String,
    /// The person's email and organisation name, as entered on the server. Optional: tokens made before they existed
    /// still verify (the signature covers whatever bytes were issued).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub email: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub orgname: String,
    pub dev: Vec<String>,
    pub min: u32,
    pub feat: Vec<String>,
    pub iat: u64,
    pub exp: u64,
    /// Licence chain: certificates from the built-in root key down to the key that signed this token (an Admin
    /// Server or ClearSpeak Cloud's online key). Empty when the root key signed it directly.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub oc: Vec<String>,
}

impl Payload {
    pub fn has_feature(&self, f: &str) -> bool {
        self.feat.iter().any(|x| x == f)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenError {
    Malformed,
    BadSignature,
    UnsupportedVersion,
    NotYetValid,
    /// Valid token whose time ran out (carried so the screen can still say who it was for).
    Expired(Box<Payload>),
    WrongDevice,
    /// A certificate in the chain is not genuine, is the wrong kind, or the token was made outside its dates.
    BadCertificate,
    /// The token asks for more than its Admin Server's certificate allows (another organisation, a feature or a length).
    NotAllowed,
}

impl TokenError {
    /// The short reason the shared vectors use.
    pub fn code(&self) -> &'static str {
        match self {
            TokenError::Malformed => "malformed",
            TokenError::BadSignature => "bad signature",
            TokenError::UnsupportedVersion => "unsupported version",
            TokenError::NotYetValid => "not yet valid",
            TokenError::Expired(_) => "expired",
            TokenError::WrongDevice => "wrong device",
            TokenError::BadCertificate => "bad certificate",
            TokenError::NotAllowed => "not allowed by certificate",
        }
    }
}

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TokenError::Malformed => write!(f, "That is not a ClearSpeak license."),
            TokenError::BadSignature => write!(f, "This license is not valid."),
            TokenError::UnsupportedVersion => write!(f, "This license is from a newer version of ClearSpeak. Update the app."),
            TokenError::NotYetValid => write!(f, "This license is not valid yet. Check that this PC's date and time are right."),
            TokenError::Expired(p) => write!(f, "This license expired (it was issued to {}). Ask your admin for a new one.", p.name),
            TokenError::WrongDevice => write!(f, "This license is for a different computer. Ask your admin for one for this PC."),
            TokenError::BadCertificate => write!(f, "This license comes from a server ClearSpeak has not approved. Ask your admin."),
            TokenError::NotAllowed => write!(f, "This license asks for more than your organisation's plan allows. Ask your admin."),
        }
    }
}

/// The person a correctly signed token was issued to, whether or not it is still valid on this PC (expiry and device
/// are not checked). For labelling only, e.g. naming this person's log folder; never for deciding access.
pub fn signed_name(token: &str, public_key: &[u8; 32]) -> Option<String> {
    let p = signed_payload(token, public_key).ok()?;
    let name = p.name.trim();
    (!name.is_empty()).then(|| name.to_string())
}

pub const CERT_PREFIX: &str = "CLNCRT1.";
const MAX_CHAIN: usize = 2;

/// A certificate in the licence chain: `CLNCRT1.<base64url payload>.<base64url signature>`. The root key signs "cloud"
/// certificates (ClearSpeak Cloud's online key) and "org" certificates (one customer's Admin Server); a cloud key may
/// sign org certificates. Twin of `licsrv/tokens.py` (`Cert`, `resolve_chain`).
#[derive(Debug, Clone, Deserialize)]
struct Cert {
    v: u32,
    kind: String,
    key: String,
    iat: u64,
    exp: u64,
    #[serde(default)]
    org: String,
    #[serde(default)]
    feat: Vec<String>,
    #[serde(default)]
    tdays: u64,
}

/// Splits `PREFIX<body>.<sig>` into the body bytes and the signature.
fn split(text: &str, prefix: &str) -> Option<(Vec<u8>, [u8; 64])> {
    let rest = text.trim().strip_prefix(prefix)?;
    let (body_b64, sig_b64) = rest.split_once('.')?;
    if sig_b64.contains('.') {
        return None;
    }
    let body = B64.decode(body_b64).ok()?;
    let sig: [u8; 64] = B64.decode(sig_b64).ok()?.try_into().ok()?;
    Some((body, sig))
}

fn sig_ok(key: &[u8; 32], body: &[u8], sig: &[u8; 64]) -> bool {
    VerifyingKey::from_bytes(key).map(|vk| vk.verify(body, &Signature::from_bytes(sig)).is_ok()).unwrap_or(false)
}

fn parse_cert(text: &str, issuer: &[u8; 32]) -> Result<(Cert, [u8; 32]), TokenError> {
    let (body, sig) = split(text, CERT_PREFIX).ok_or(TokenError::BadCertificate)?;
    if !sig_ok(issuer, &body, &sig) {
        return Err(TokenError::BadCertificate);
    }
    let c: Cert = serde_json::from_slice(&body).map_err(|_| TokenError::BadCertificate)?;
    let key: [u8; 32] = B64.decode(&c.key).ok().and_then(|k| k.try_into().ok()).ok_or(TokenError::BadCertificate)?;
    let kind_ok = c.kind == "cloud" || (c.kind == "org" && !c.org.is_empty() && c.tdays > 0);
    if c.v != 1 || !kind_ok {
        return Err(TokenError::BadCertificate);
    }
    Ok((c, key))
}

/// Walks the chain from the root key: (key that must have signed the token, last certificate, org certificate).
fn resolve_chain(chain: &[String], root: &[u8; 32]) -> Result<([u8; 32], Option<Cert>, Option<Cert>), TokenError> {
    if chain.len() > MAX_CHAIN {
        return Err(TokenError::BadCertificate);
    }
    let (mut issuer, mut parent, mut org): ([u8; 32], Option<Cert>, Option<Cert>) = (*root, None, None);
    for text in chain {
        let (c, key) = parse_cert(text, &issuer)?;
        if let Some(p) = &parent {
            if p.kind != "cloud" || c.kind != "org" || c.iat + SKEW_SECS < p.iat || c.iat > p.exp {
                return Err(TokenError::BadCertificate);
            }
        }
        if c.kind == "org" {
            org = Some(c.clone());
        }
        issuer = key;
        parent = Some(c);
    }
    Ok((issuer, parent, org))
}

/// Only the chain, read before the signature is checked (it says which key must have signed).
#[derive(Deserialize)]
struct ChainOnly {
    #[serde(default)]
    oc: Vec<String>,
}

/// The payload of a genuine token: signature, certificate chain and the limits of the chain hold (expiry and device
/// are not checked).
fn signed_payload(token: &str, public_key: &[u8; 32]) -> Result<Payload, TokenError> {
    signed_payload_and_key(token, public_key).map(|(p, _)| p)
}

/// [`signed_payload`] and the key that signed the token.
fn signed_payload_and_key(token: &str, public_key: &[u8; 32]) -> Result<(Payload, [u8; 32]), TokenError> {
    let (body, sig) = split(token, PREFIX).ok_or(TokenError::Malformed)?;
    let chain = serde_json::from_slice::<ChainOnly>(&body).map_err(|_| TokenError::BadSignature)?.oc;
    let (signer, last, org) = resolve_chain(&chain, public_key)?;
    if !sig_ok(&signer, &body, &sig) {
        return Err(TokenError::BadSignature);
    }
    // Only after the signature holds do we trust the rest of the bytes.
    let p: Payload = serde_json::from_slice(&body).map_err(|_| TokenError::Malformed)?;
    if let Some(c) = &last {
        if p.iat + SKEW_SECS < c.iat || p.iat > c.exp {
            return Err(TokenError::BadCertificate);
        }
    }
    if let Some(c) = &org {
        let feats_ok = p.feat.iter().all(|f| c.feat.contains(f));
        if p.org != c.org || !feats_ok || p.exp.saturating_sub(p.iat) > c.tdays * 86_400 {
            return Err(TokenError::NotAllowed);
        }
    }
    Ok((p, signer))
}

/// The key that signed a genuine token (the last key of its `oc` chain, or `public_key` when there is no chain) and
/// its payload. Expiry and device are not checked. Other documents from the same server (an Admin Server's policy) are
/// checked against this key.
pub fn signing_key(token: &str, public_key: &[u8; 32]) -> Result<([u8; 32], Payload), TokenError> {
    signed_payload_and_key(token, public_key).map(|(p, k)| (k, p))
}

/// The body of `<prefix><base64url body>.<base64url signature>` when `key` signed exactly those body bytes.
pub fn open_signed(text: &str, prefix: &str, key: &[u8; 32]) -> Option<Vec<u8>> {
    let (body, sig) = split(text, prefix)?;
    sig_ok(key, &body, &sig).then_some(body)
}

/// Dev/test tool: `<prefix><base64url body>.<base64url signature>` (the format of tokens, certificates and policies).
pub fn sign_bytes(prefix: &str, body: &[u8], secret: &[u8; 32]) -> String {
    let sig = SigningKey::from_bytes(secret).sign(body);
    format!("{prefix}{}.{}", B64.encode(body), B64.encode(sig.to_bytes()))
}

/// Checks `token` against `public_key` for the PC whose component texts are `current`, at `now` (unix seconds).
pub fn verify(token: &str, public_key: &[u8; 32], current: &[String], now: u64) -> Result<Payload, TokenError> {
    let p = signed_payload(token, public_key)?;
    check(p, current, now)
}

fn check(p: Payload, current: &[String], now: u64) -> Result<Payload, TokenError> {
    if p.v != 1 {
        return Err(TokenError::UnsupportedVersion);
    }
    if now + SKEW_SECS < p.iat {
        return Err(TokenError::NotYetValid);
    }
    if now >= p.exp {
        return Err(TokenError::Expired(Box::new(p)));
    }
    if !device::matches(&p.dev, current, p.min) {
        return Err(TokenError::WrongDevice);
    }
    Ok(p)
}

/// Dev/pilot tool (`licensegen`): makes a token. The app never calls this.
pub fn sign(p: &Payload, secret: &[u8; 32]) -> String {
    let body = serde_json::to_vec(p).expect("payload serialises");
    let sig = SigningKey::from_bytes(secret).sign(&body);
    format!("{PREFIX}{}.{}", B64.encode(&body), B64.encode(sig.to_bytes()))
}

pub fn public_key_of(secret: &[u8; 32]) -> [u8; 32] {
    SigningKey::from_bytes(secret).verifying_key().to_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{texts, Components};

    const SECRET: [u8; 32] = [3u8; 32];

    /// A PC whose guid and bios serial both follow `g` (the CPU model is the same for every PC here, like real life).
    fn pc(g: &str) -> Components {
        Components { guid: Some(g.into()), bios: Some(format!("sn-{g}")), cpu: Some("cpu".into()), disk: None }
    }

    fn payload(dev: Vec<String>, iat: u64, exp: u64) -> Payload {
        Payload { v: 1, lid: "l".into(), org: "o".into(), uid: "u".into(), email: String::new(), orgname: String::new(), name: "Asha".into(), dev, min: 2, feat: vec!["accent".into(), "nc".into()], iat, exp, oc: Vec::new() }
    }

    #[test]
    fn a_token_verifies_on_its_pc_only_and_only_in_time() {
        let pk = public_key_of(&SECRET);
        let me = texts(&pc("g1"));
        let t = sign(&payload(me.clone(), 200_000, 400_000), &SECRET);
        let p = verify(&t, &pk, &me, 250_000).unwrap();
        assert!(p.has_feature("accent") && !p.has_feature("bvc"));
        assert_eq!(verify(&t, &pk, &texts(&pc("g2")), 250_000), Err(TokenError::WrongDevice));
        assert!(matches!(verify(&t, &pk, &me, 400_000), Err(TokenError::Expired(_))));
        assert_eq!(verify(&t, &pk, &me, 200_000 - 86_401), Err(TokenError::NotYetValid));
        assert!(verify(&t, &pk, &me, 200_000 - 86_000).is_ok(), "a clock one day behind is tolerated");
    }

    #[test]
    fn signing_key_and_open_signed() {
        let pk = public_key_of(&SECRET);
        let t = sign(&payload(texts(&pc("g1")), 1, 2), &SECRET);
        let (k, p) = signing_key(&t, &pk).unwrap();
        assert_eq!(k, pk, "no chain: the root key signed it");
        assert_eq!(p.org, "o");
        assert!(signing_key(&sign(&payload(Vec::new(), 1, 2), &[9u8; 32]), &pk).is_err());
        let doc = sign_bytes("CLNPOL1.", br#"{"v":1}"#, &SECRET);
        assert_eq!(open_signed(&doc, "CLNPOL1.", &pk).as_deref(), Some(&br#"{"v":1}"#[..]));
        assert_eq!(open_signed(&doc, "CLNPOL1.", &public_key_of(&[9u8; 32])), None, "another key");
        assert_eq!(open_signed(&doc, "CLNAI1.", &pk), None, "another prefix");
    }

    #[test]
    fn signed_name_reads_any_genuine_token_and_nothing_else() {
        let pk = public_key_of(&SECRET);
        let t = sign(&payload(texts(&pc("g1")), 1, 2), &SECRET); // long expired, another PC: still names the person
        assert_eq!(signed_name(&t, &pk).as_deref(), Some("Asha"));
        assert_eq!(signed_name(&sign(&payload(Vec::new(), 1, 2), &[9u8; 32]), &pk), None, "not our signature");
        assert_eq!(signed_name("", &pk), None);
        assert_eq!(signed_name("CLNAI1.a.b", &pk), None);
    }

    #[test]
    fn a_foreign_or_edited_token_is_refused_and_garbage_does_not_panic() {
        let pk = public_key_of(&SECRET);
        let me = texts(&pc("g1"));
        let other = sign(&payload(me.clone(), 1, 9_000), &[9u8; 32]);
        assert_eq!(verify(&other, &pk, &me, 5), Err(TokenError::BadSignature));
        for bad in ["", "hello", "CLNAI1.", "CLNAI1.a", "CLNAI1.a.b", "CLNAI1.!!.!!", "CLNAI1.a.b.c", "CLNAI-x.y"] {
            assert_eq!(verify(bad, &pk, &me, 5), Err(TokenError::Malformed), "{bad:?}");
        }
    }
}
