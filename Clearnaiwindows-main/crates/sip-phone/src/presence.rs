//! Colleagues' status (busy lamp field): one SUBSCRIBE to the `dialog` event package (RFC 4235) per watched
//! extension, kept alive by refreshing it; the PBX answers with NOTIFYs whose dialog-info XML says whether that phone
//! is idle, ringing or on a call. Asterisk / FreePBX (hints), 3CX and FreeSWITCH all serve this.
//!
//! The NOTIFYs are not tied to an INVITE dialog, so the incoming loop hands them to the core by Call-ID
//! (`Internal::Presence`) and this module only sends and refreshes the subscriptions.

use crate::core::Internal;
use crate::Presence;
use rsipstack::dialog::authenticate::{handle_client_authenticate, Credential};
use rsipstack::sip::{self as rsip, Header, HeadersExt, Method, SipMessage, StatusCodeKind, Uri};
use rsipstack::transaction::endpoint::EndpointInnerRef;
use rsipstack::transaction::key::{TransactionKey, TransactionRole};
use rsipstack::transaction::{make_tag, Transaction};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

/// Subscription lifetime asked for; refreshed a minute before it ends.
const EXPIRES: u32 = 600;
const RETRY_AFTER: Duration = Duration::from_secs(60);

pub(crate) struct Sub {
    pub inner: EndpointInnerRef,
    pub aor: Uri,
    pub contact: Uri,
    pub credential: Credential,
    pub target: Uri,
    pub call_id: String,
    pub stack: u64,
}

/// Keeps the subscription to one extension alive until `cancel`.
pub(crate) async fn watch_loop(sub: Sub, cancel: CancellationToken, tx: UnboundedSender<Internal>) {
    let from_tag = make_tag();
    let mut to_tag: Option<String> = None;
    let mut seq = 1u32;
    loop {
        let r = tokio::select! {
            _ = cancel.cancelled() => break,
            r = subscribe(&sub, &from_tag, to_tag.as_deref(), &mut seq, EXPIRES) => r,
        };
        let wait = match r {
            Ok(tag) => {
                if tag.is_some() {
                    to_tag = tag;
                }
                Duration::from_secs((EXPIRES - 60) as u64)
            }
            Err(_) => {
                // Not served (no hint for that extension, or presence switched off on the PBX): shown as unknown.
                to_tag = None;
                let _ = tx.send(Internal::Presence { stack: sub.stack, call_id: sub.call_id.clone(), state: Presence::Unknown });
                RETRY_AFTER
            }
        };
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(wait) => {}
        }
    }
    // Polite end (best effort, the transport may already be closing).
    if to_tag.is_some() {
        let _ = tokio::time::timeout(Duration::from_secs(2), subscribe(&sub, &from_tag, to_tag.as_deref(), &mut seq, 0)).await;
    }
}

/// One SUBSCRIBE (with digest authentication when challenged). Ok = accepted, with the PBX's tag for refreshes.
async fn subscribe(sub: &Sub, from_tag: &rsip::param::Tag, to_tag: Option<&str>, seq: &mut u32, expires: u32) -> Result<Option<String>, String> {
    let via = sub.inner.get_via(None, None).map_err(|e| e.to_string())?;
    let from = rsip::typed::From { display_name: None, uri: sub.aor.clone(), params: vec![] }.with_tag(from_tag.clone());
    let mut to = rsip::typed::To { display_name: None, uri: sub.target.clone(), params: vec![] };
    if let Some(t) = to_tag {
        to = to.with_tag(t.to_string().into());
    }
    let mut req = sub.inner.make_request(Method::Subscribe, sub.target.clone(), via, from, to, *seq, Some(sub.call_id.clone().into()));
    req.headers.push(rsip::typed::Contact { display_name: None, uri: sub.contact.clone(), params: vec![] }.into());
    req.headers.push(Header::Event("dialog".into()));
    req.headers.push(Header::Accept("application/dialog-info+xml".into()));
    req.headers.push(Header::Expires(expires.into()));
    let key = TransactionKey::from_request(&req, TransactionRole::Client).map_err(|e| e.to_string())?;
    let mut tx = Transaction::new_client(key, req, sub.inner.clone(), None);
    tx.send().await.map_err(|e| e.to_string())?;
    let mut authed = false;
    while let Some(msg) = tx.receive().await {
        let SipMessage::Response(resp) = msg else { continue };
        let code = u16::from(resp.status_code.clone());
        match resp.status_code.kind() {
            StatusCodeKind::Provisional => continue,
            StatusCodeKind::Successful => {
                *seq += 1;
                let tag = resp.to_header().ok().and_then(|h| h.tag().ok().flatten()).map(|t| t.to_string());
                return Ok(tag);
            }
            _ if (code == 401 || code == 407) && !authed => {
                authed = true;
                *seq += 1;
                tx = handle_client_authenticate(*seq, &tx, resp, &sub.credential).await.map_err(|e| e.to_string())?;
                tx.send().await.map_err(|e| e.to_string())?;
            }
            _ => {
                *seq += 1;
                return Err(format!("{code}"));
            }
        }
    }
    *seq += 1;
    Err("no answer".into())
}

/// What a dialog-info document says about the phone: any confirmed dialog = on a call, else any early one = ringing,
/// else available. Not a full XML parser: the states are all this needs.
pub fn parse_dialog_info(body: &str) -> Presence {
    let b = body.to_ascii_lowercase();
    let states: Vec<&str> = b.split("<state").skip(1).filter_map(|rest| rest.split_once('>').and_then(|(_, v)| v.split('<').next())).map(str::trim).collect();
    if states.iter().any(|s| *s == "confirmed") {
        Presence::OnCall
    } else if states.iter().any(|s| matches!(*s, "early" | "proceeding" | "trying")) {
        Presence::Ringing
    } else {
        Presence::Available
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_dialog_info() {
        let idle = r#"<?xml version="1.0"?><dialog-info xmlns="urn:ietf:params:xml:ns:dialog-info" version="1" state="full" entity="sip:1022@pbx"/>"#;
        assert_eq!(parse_dialog_info(idle), Presence::Available);
        let ringing = r#"<dialog-info version="2" state="full" entity="sip:1022@pbx"><dialog id="a" direction="recipient"><state>early</state></dialog></dialog-info>"#;
        assert_eq!(parse_dialog_info(ringing), Presence::Ringing);
        let busy = r#"<dialog-info version="3" state="full"><dialog id="a"><state event="answered">Confirmed</state></dialog></dialog-info>"#;
        assert_eq!(parse_dialog_info(busy), Presence::OnCall);
        let ended = r#"<dialog-info version="4" state="full"><dialog id="a"><state>terminated</state></dialog></dialog-info>"#;
        assert_eq!(parse_dialog_info(ended), Presence::Available);
    }
}
