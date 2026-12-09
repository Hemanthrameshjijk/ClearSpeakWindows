//! The phone's brain: one task that owns the account and the six lines. Commands from the app, SIP dialog events and
//! the results of slow SIP requests (INVITE, re-INVITE, REFER, REGISTER, run on their own tasks) all arrive as
//! [`Internal`] messages, so the state is only ever changed in one place.

use crate::media::{self, MediaRef};
use crate::sdp::{self, Codec, Direction as SdpDir};
use crate::{Account, CallRecord, Command, Direction, LineSnap, LineState, Presence, RegState, Snapshot, Transport, LINES};
use rsipstack::dialog::authenticate::Credential;
use rsipstack::dialog::dialog::{Dialog, DialogState, DialogStateSender, TerminatedReason, TransactionHandle};
use rsipstack::dialog::dialog_layer::DialogLayer;
use rsipstack::dialog::invitation::InviteOption;
use rsipstack::dialog::invite_dialog::InviteDialog;
use rsipstack::dialog::registration::{backoff_interval, refresh_interval, Registration};
use rsipstack::dialog::DialogId;
use rsipstack::sip::{self as rsip, Header, HeadersExt, Method, StatusCode, StatusCodeKind, Uri};
use rsipstack::transaction::endpoint::EndpointInnerRef;
use rsipstack::transaction::key::TransactionRole;
use rsipstack::transaction::TransactionReceiver;
use rsipstack::transport::udp::UdpConnection;
use rsipstack::transport::TransportLayer;
use rsipstack::EndpointBuilder;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio_util::sync::CancellationToken;

const HISTORY_MAX: usize = 50;
const AUTO_ANSWER_AFTER: Duration = Duration::from_secs(1);
const TRANSFER_WAIT: Duration = Duration::from_secs(8);
const DEFAULT_EXPIRES: u32 = 300;
/// Not signed in (no answer, or refused): try again this often (the offline banner says so).
const REG_RETRY: Duration = Duration::from_secs(10);

pub(crate) enum Internal {
    Cmd(Command),
    Dialog(u64, DialogState),
    InviteDone { line: usize, gen: u64, result: Result<(DialogId, Option<rsip::Response>), String> },
    Registered { stack: u64, result: Result<u32, String> },
    HoldDone { line: usize, gen: u64, answer: Option<String> },
    ReferDone { line: usize, gen: u64, result: Result<(), String> },
    AutoAnswer { line: usize, gen: u64 },
    TransferTimeout { line: usize, gen: u64 },
    /// A watched extension's status (from a NOTIFY, or Unknown when its subscription failed).
    Presence { stack: u64, call_id: String, state: Presence },
}

#[derive(Default)]
struct Line {
    gen: u64,
    state: LineState,
    dialog: Option<InviteDialog>,
    call_id: String,
    remote: String,
    remote_name: String,
    incoming: bool,
    ringing: bool,
    /// Incoming: when it started ringing here.
    rang: Option<Instant>,
    ring_secs: u32,
    /// The agent turned it away (decline, or do not disturb).
    declined: bool,
    /// The other side ended the call (their BYE or CANCEL).
    they_ended: bool,
    /// Attended transfer: this call consults a colleague about the caller on that line.
    consult_of: Option<usize>,
    /// Outgoing: the address called (Refer-To of an attended transfer).
    target: Option<Uri>,
    answered: Option<Instant>,
    local_hold: bool,
    /// The direction the other side last offered (their hold).
    remote_offer_dir: SdpDir,
    conf: bool,
    transferring: bool,
    transfer_to: String,
    /// Incoming: their offer, until answered.
    offer: Option<sdp::Remote>,
    /// Bound RTP socket waiting for the answer.
    rtp: Option<tokio::net::UdpSocket>,
    local: Option<sdp::Local>,
    codec: Codec,
    dtmf_pt: Option<u8>,
    media_on: bool,
    recording: bool,
}

struct Stack {
    gen: u64,
    cancel: CancellationToken,
    inner: EndpointInnerRef,
    dialogs: Arc<DialogLayer>,
    state_tx: DialogStateSender,
    contact: Uri,
    aor: Uri,
    credential: Credential,
    local_ip: IpAddr,
    /// host[:port] that bare numbers are dialled at (empty: direct calls only).
    domain: String,
    transport: Transport,
    registrar: Option<Uri>,
    account: Account,
}

impl Stack {
    fn target_uri(&self, target: &str) -> Result<Uri, String> {
        let t = target.trim().trim_start_matches("tel:");
        if t.is_empty() {
            return Err("Type a number first".into());
        }
        let mut s = if t.starts_with("sip:") || t.starts_with("sips:") {
            t.to_string()
        } else if t.contains('@') {
            format!("sip:{t}")
        } else {
            if self.domain.is_empty() {
                return Err("No server: call user@host".into());
            }
            let user: String = t.chars().filter(|c| !c.is_whitespace() && !matches!(c, '-' | '(' | ')' | '.')).collect();
            format!("sip:{user}@{}", self.domain)
        };
        if self.transport == Transport::Tcp && !s.contains("transport=") {
            s.push_str(";transport=tcp");
        }
        Uri::try_from(s).map_err(|e| format!("Not a valid number or address ({e})"))
    }
}

pub(crate) struct Core {
    snap: Arc<Mutex<Snapshot>>,
    media: MediaRef,
    tx: UnboundedSender<Internal>,
    recordings: PathBuf,
    stack: Option<Stack>,
    next_stack: u64,
    next_gen: u64,
    lines: [Line; LINES],
    reg: RegState,
    reg_text: String,
    dnd: bool,
    auto_answer: bool,
    auto_conference: bool,
    muted: bool,
    mic_gain: f32,
    speaker_gain: f32,
    history: Vec<CallRecord>,
    next_record: u64,
    note: Option<(u64, String)>,
    /// Watched extensions (busy lamp field), their status, and the Call-ID of each subscription.
    watch: Vec<String>,
    presence: Vec<(String, Presence)>,
    watch_calls: Vec<(String, String)>,
    watch_cancel: Option<CancellationToken>,
    /// The account last signed in with (for Retry), until signing out.
    account: Option<Account>,
}

/// The telephone-event list for an SDP built for `codec`.
fn dtmf_list(codec: Codec, pt: Option<u8>) -> Vec<(u8, u32)> {
    pt.map(|p| vec![(p, codec.clock())]).unwrap_or_default()
}

/// Percent-encodes a value for a SIP URI header (the Replaces of an attended transfer).
fn uri_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Refer-To of an attended transfer: the colleague's address, with a Replaces naming our consultation call with them
/// (RFC 3891), so their phone swaps our call for the caller's without ringing again.
fn replaces_refer_to(target: &Uri, consult: &DialogId) -> String {
    let replaces = format!("{};to-tag={};from-tag={}", consult.call_id, consult.remote_tag, consult.local_tag);
    format!("<{target}?Replaces={}>", uri_escape(&replaces))
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn random_u64() -> u64 {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
    let mut x = t ^ 0x2545_F491_4F6C_DD1D;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    x & 0x7FFF_FFFF_FFFF
}

/// "2026-12-08_14-03-22" (UTC) for file names.
fn stamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}_{:02}-{:02}-{:02}", rem / 3600, rem / 60 % 60, rem % 60)
}

pub(crate) fn status_text(code: &StatusCode) -> String {
    let n = u16::from(code.clone());
    match n {
        401 | 407 => "Wrong username or password".into(),
        403 => "Refused by the server (403)".into(),
        404 => "Number not found".into(),
        408 => "No answer".into(),
        480 => "Not available".into(),
        486 | 600 => "Busy".into(),
        487 => "Cancelled".into(),
        488 | 606 => "No common voice format".into(),
        503 => "Server unavailable (503)".into(),
        603 => "Declined".into(),
        _ => format!("Failed ({n})"),
    }
}

/// (number, display name) from a request's From header.
fn identity(req: &rsip::Request) -> (String, String) {
    let from = req.headers.iter().find_map(|h| if let Header::From(f) = h { Some(f.to_string()) } else { None }).unwrap_or_default();
    let value = from.split_once(':').map(|(k, v)| if k.trim().eq_ignore_ascii_case("from") { v } else { from.as_str() }).unwrap_or(&from);
    let name = value.split('"').nth(1).map(str::to_string).unwrap_or_else(|| {
        let before = value.split('<').next().unwrap_or("").trim();
        if value.contains('<') { before.to_string() } else { String::new() }
    });
    let number = value
        .split("sip:")
        .nth(1)
        .or_else(|| value.split("sips:").nth(1))
        .map(|rest| rest.split(['@', '>', ';']).next().unwrap_or("").to_string())
        .unwrap_or_else(|| "Unknown".into());
    (number, name)
}

/// The local address that reaches `host:port`.
async fn local_ip_towards(host: &str, port: u16) -> Result<IpAddr, String> {
    let addr = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("Server not found: {host} ({e})"))?
        .find(|a| a.is_ipv4())
        .ok_or_else(|| format!("Server not found: {host}"))?;
    let s = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| e.to_string())?;
    s.connect(addr).map_err(|e| format!("No network route to {host} ({e})"))?;
    Ok(s.local_addr().map_err(|e| e.to_string())?.ip())
}

fn split_host_port(s: &str) -> (String, u16) {
    match s.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (h.to_string(), p.parse().unwrap_or(5060)),
        _ => (s.to_string(), 5060),
    }
}

fn sdp_header() -> Vec<Header> {
    vec![Header::ContentType("application/sdp".into())]
}

async fn incoming_loop(
    dialogs: Arc<DialogLayer>,
    mut incoming: TransactionReceiver,
    state_tx: DialogStateSender,
    contact: Uri,
    core: UnboundedSender<Internal>,
    stack: u64,
) {
    while let Some(mut tx) = incoming.recv().await {
        let has_tag = tx.original.to_header().ok().and_then(|h| h.tag().ok().flatten()).is_some();
        // A watched colleague's status: not part of any call.
        if tx.original.method == Method::Notify && dialogs.match_dialog(&tx).is_none() {
            let event = tx.original.headers.iter().find_map(|h| if let Header::Event(e) = h { Some(e.to_string()) } else { None }).unwrap_or_default();
            if event.to_ascii_lowercase().contains("dialog") {
                let call_id = tx.original.call_id_header().map(|c| c.value().to_string()).unwrap_or_default();
                let body = String::from_utf8_lossy(&tx.original.body).to_string();
                let _ = tx.reply(StatusCode::OK).await;
                let _ = core.send(Internal::Presence { stack, call_id, state: crate::presence::parse_dialog_info(&body) });
                continue;
            }
        }
        if has_tag {
            match dialogs.match_dialog(&tx) {
                Some(mut d) => {
                    tokio::spawn(async move {
                        let _ = d.handle(&mut tx).await;
                    });
                }
                None => {
                    let _ = tx.reply(StatusCode::CallTransactionDoesNotExist).await;
                }
            }
            continue;
        }
        match tx.original.method {
            Method::Invite | Method::Ack => match dialogs.get_or_create_server_invite(&tx, state_tx.clone(), None, Some(contact.clone())) {
                Ok(mut d) => {
                    tokio::spawn(async move {
                        let _ = d.handle(&mut tx).await;
                    });
                }
                Err(_) => {
                    let _ = tx.reply(StatusCode::CallTransactionDoesNotExist).await;
                }
            },
            _ => {
                let _ = tx.reply(StatusCode::OK).await;
            }
        }
    }
}

async fn reg_loop(inner: EndpointInnerRef, registrar: Uri, cred: Credential, expires: u32, cancel: CancellationToken, tx: UnboundedSender<Internal>, stack: u64) {
    let mut reg = Registration::new(inner, Some(cred));
    let mut failures = 0u32;
    loop {
        let r = tokio::select! {
            _ = cancel.cancelled() => return,
            r = reg.register(registrar.clone(), Some(expires)) => r,
        };
        let wait = match r {
            Ok(resp) if resp.status_code.kind() == StatusCodeKind::Successful => {
                failures = 0;
                let e = reg.expires().max(30);
                let _ = tx.send(Internal::Registered { stack, result: Ok(e) });
                refresh_interval(e)
            }
            Ok(resp) => {
                failures += 1;
                let _ = tx.send(Internal::Registered { stack, result: Err(status_text(&resp.status_code)) });
                backoff_interval(failures).min(REG_RETRY)
            }
            Err(e) => {
                failures += 1;
                let _ = tx.send(Internal::Registered { stack, result: Err(format!("No answer from the server ({e})")) });
                backoff_interval(failures).min(REG_RETRY)
            }
        };
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

impl Core {
    pub(crate) fn new(snap: Arc<Mutex<Snapshot>>, media: MediaRef, tx: UnboundedSender<Internal>, recordings: PathBuf) -> Self {
        Core {
            snap,
            media,
            tx,
            recordings,
            stack: None,
            next_stack: 1,
            next_gen: 1,
            lines: Default::default(),
            reg: RegState::Off,
            reg_text: "Not signed in".into(),
            dnd: false,
            auto_answer: false,
            auto_conference: false,
            muted: false,
            mic_gain: 1.0,
            speaker_gain: 1.0,
            history: Vec::new(),
            next_record: 1,
            note: None,
            watch: Vec::new(),
            presence: Vec::new(),
            watch_calls: Vec::new(),
            watch_cancel: None,
            account: None,
        }
    }

    pub(crate) async fn run(mut self, mut rx: UnboundedReceiver<Internal>) {
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        loop {
            tokio::select! {
                m = rx.recv() => match m {
                    Some(m) => self.handle(m).await,
                    None => break,
                },
                _ = tick.tick() => {}
            }
            self.publish();
        }
    }

    fn say(&mut self, text: impl Into<String>) {
        let n = self.note.as_ref().map(|(n, _)| n + 1).unwrap_or(1);
        self.note = Some((n, text.into()));
    }

    fn media(&self) -> std::sync::MutexGuard<'_, media::Media> {
        self.media.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn publish(&self) {
        let m = self.media();
        let lines = self
            .lines
            .iter()
            .enumerate()
            .map(|(i, l)| {
                let st = m.stats(i);
                LineSnap {
                    state: l.state,
                    remote: l.remote.clone(),
                    remote_name: l.remote_name.clone(),
                    incoming: l.incoming,
                    ringing: l.ringing,
                    connected_secs: l.answered.map(|t| t.elapsed().as_secs() as u32).unwrap_or(0),
                    remote_hold: l.state != LineState::Idle && l.remote_offer_dir != SdpDir::SendRecv,
                    conf: l.conf,
                    recording: l.recording,
                    transferring: l.transferring,
                    consult_of: l.consult_of,
                    codec: if l.media_on { l.codec.name().to_string() } else { String::new() },
                    level: st.level,
                    rx_packets: st.rx_packets,
                    tx_packets: st.tx_packets,
                }
            })
            .collect();
        let mic_level = m.mic_level;
        drop(m);
        let s = Snapshot {
            reg: self.reg,
            reg_text: self.reg_text.clone(),
            user: self.stack.as_ref().map(|s| s.account.user.clone()).unwrap_or_default(),
            lines,
            dnd: self.dnd,
            auto_answer: self.auto_answer,
            auto_conference: self.auto_conference,
            muted: self.muted,
            mic_gain: self.mic_gain,
            speaker_gain: self.speaker_gain,
            history: self.history.clone(),
            note: self.note.clone(),
            presence: self.presence.clone(),
            mic_level,
        };
        *self.snap.lock().unwrap_or_else(|e| e.into_inner()) = s;
    }

    fn line_by_call(&self, call_id: &str) -> Option<usize> {
        self.lines.iter().position(|l| l.state != LineState::Idle && l.call_id == call_id)
    }

    fn new_gen(&mut self) -> u64 {
        self.next_gen += 1;
        self.next_gen
    }

    async fn handle(&mut self, m: Internal) {
        match m {
            Internal::Cmd(c) => self.command(c).await,
            Internal::Dialog(stack, st) => {
                if self.stack.as_ref().is_some_and(|s| s.gen == stack) {
                    self.on_dialog(st).await;
                }
            }
            Internal::InviteDone { line, gen, result } => self.invite_done(line, gen, result),
            Internal::Registered { stack, result } => {
                let Some(s) = self.stack.as_ref().filter(|s| s.gen == stack) else { return };
                match result {
                    Ok(_) => {
                        self.reg = RegState::On;
                        self.reg_text = format!("Signed in as {}@{}", s.account.user, s.domain);
                    }
                    Err(e) => {
                        self.reg = RegState::Failed;
                        self.reg_text = e;
                    }
                }
            }
            Internal::HoldDone { line, gen, answer } => {
                if self.lines[line].gen != gen {
                    return;
                }
                match answer.as_deref().and_then(sdp::parse) {
                    Some(r) => {
                        let l = &self.lines[line];
                        let codec = r.keep_or_pick(l.codec);
                        let dtmf = r.dtmf_for(codec).or(l.dtmf_pt);
                        media::update_remote(&self.media, line, r.addr, codec, dtmf);
                        self.lines[line].codec = codec;
                        self.lines[line].dtmf_pt = dtmf;
                    }
                    None => self.say(format!("Line {}: the other side did not confirm the hold", line + 1)),
                }
            }
            Internal::ReferDone { line, gen, result } => {
                if self.lines[line].gen != gen {
                    return;
                }
                match result {
                    Ok(()) => {
                        let to = self.lines[line].transfer_to.clone();
                        self.say(format!("Transferring to {to}\u{2026}"));
                        let tx = self.tx.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(TRANSFER_WAIT).await;
                            let _ = tx.send(Internal::TransferTimeout { line, gen });
                        });
                    }
                    Err(e) => {
                        self.lines[line].transferring = false;
                        self.say(format!("Transfer failed: {e}"));
                    }
                }
            }
            Internal::AutoAnswer { line, gen } => {
                if self.lines[line].gen == gen && self.lines[line].state == LineState::Ringing {
                    self.answer(line).await;
                }
            }
            Internal::TransferTimeout { line, gen } => {
                if self.lines[line].gen == gen && self.lines[line].transferring {
                    self.transfer_succeeded(line);
                }
            }
            Internal::Presence { stack, call_id, state } => {
                if !self.stack.as_ref().is_some_and(|s| s.gen == stack) {
                    return;
                }
                let Some(ext) = self.watch_calls.iter().find(|(c, _)| *c == call_id).map(|(_, e)| e.clone()) else { return };
                if let Some(p) = self.presence.iter_mut().find(|(e, _)| *e == ext) {
                    p.1 = state;
                }
            }
        }
    }

    /// The transfer of `line` went through: the call (and its consultation call, if any) ends here.
    fn transfer_succeeded(&mut self, line: usize) {
        let to = self.lines[line].transfer_to.clone();
        if let Some(c) = (0..LINES).find(|&j| self.lines[j].consult_of == Some(line)) {
            self.lines[c].consult_of = None;
            self.hangup(c, Some(format!("Handed the caller to {to}")));
        }
        self.hangup(line, Some(format!("Transferred to {to}")));
    }

    async fn command(&mut self, c: Command) {
        match c {
            Command::SignIn(account) => self.sign_in(account).await,
            Command::SignOut => {
                self.sign_out().await;
                self.account = None;
            }
            Command::Retry => {
                if let Some(account) = self.account.clone() {
                    if !self.lines.iter().any(|l| l.state != LineState::Idle) {
                        self.sign_in(account).await;
                    }
                }
            }
            Command::Dial { line, target } if line < LINES => {
                self.dial(line, target).await;
            }
            Command::Answer { line } if line < LINES => self.answer(line).await,
            Command::Hangup { line } if line < LINES => self.hangup(line, None),
            Command::Hold { line, on } if line < LINES => self.hold(line, on),
            Command::Focus { line } if line < LINES => self.focus(line),
            Command::Transfer { line, target } if line < LINES => self.transfer(line, target),
            Command::Consult { line, target } if line < LINES => self.consult(line, target).await,
            Command::CompleteTransfer { line } if line < LINES => self.complete_transfer(line),
            Command::CancelConsult { line } if line < LINES => self.cancel_consult(line),
            Command::Watch(list) => {
                let mut list: Vec<String> = list.into_iter().map(|e| e.trim().to_string()).filter(|e| !e.is_empty()).collect();
                list.dedup();
                if list != self.watch {
                    self.watch = list;
                    self.start_watch();
                }
            }
            Command::Dtmf { line, digit } if line < LINES => self.dtmf(line, digit),
            Command::Conference => self.conference(),
            Command::Record { line, on } if line < LINES => self.record(line, on),
            Command::SetDnd(on) => self.dnd = on,
            Command::SetAutoAnswer(on) => self.auto_answer = on,
            Command::SetAutoConference(on) => self.auto_conference = on,
            Command::Mute(on) => {
                self.muted = on;
                self.media().muted = on;
            }
            Command::MicGain(g) => {
                self.mic_gain = g.clamp(0.0, 2.0);
                self.media().mic_gain = self.mic_gain;
            }
            Command::SpeakerGain(g) => {
                self.speaker_gain = g.clamp(0.0, 2.0);
                self.media().speaker_gain = self.speaker_gain;
            }
            _ => {}
        }
    }

    // -----------------------------------------------------------------------------------------------------------
    // Account
    // -----------------------------------------------------------------------------------------------------------

    async fn sign_in(&mut self, account: Account) {
        if self.stack.is_some() {
            self.sign_out().await;
        }
        self.account = Some(account.clone());
        self.reg = RegState::SigningIn;
        self.reg_text = "Signing in\u{2026}".into();
        self.publish();
        match self.start_stack(account).await {
            Ok(()) => {
                if self.stack.as_ref().is_some_and(|s| s.registrar.is_none()) {
                    self.reg = RegState::On;
                    self.reg_text = "Ready for direct calls (no server)".into();
                }
            }
            Err(e) => {
                self.reg = RegState::Failed;
                self.reg_text = e;
            }
        }
    }

    async fn start_stack(&mut self, account: Account) -> Result<(), String> {
        if account.user.trim().is_empty() {
            return Err("Type the username first".into());
        }
        if account.transport == Transport::Tls {
            return Err("TLS is not available yet: choose UDP or TCP".into());
        }
        let server = account.server.trim().trim_start_matches("sip:").trim_end_matches('/').to_string();
        let local_ip = match account.local_ip {
            Some(ip) => ip,
            None if !server.is_empty() => {
                let (host, port) = split_host_port(&server);
                local_ip_towards(&host, port).await?
            }
            None => IpAddr::V4(Ipv4Addr::LOCALHOST),
        };
        let cancel = CancellationToken::new();
        let tl = TransportLayer::new(cancel.clone());
        let conn = UdpConnection::create_connection(SocketAddr::new(local_ip, account.local_port), None, Some(cancel.child_token()))
            .await
            .map_err(|e| format!("Cannot open the SIP port ({e})"))?;
        tl.add_transport(conn.into());
        let endpoint = EndpointBuilder::new()
            .with_cancel_token(cancel.clone())
            .with_transport_layer(tl)
            .with_user_agent(&format!("ClearSpeak/{}", env!("CARGO_PKG_VERSION")))
            .build();
        let incoming = endpoint.incoming_transactions().map_err(|e| e.to_string())?;
        let inner = endpoint.inner.clone();
        let dialogs = Arc::new(DialogLayer::new(inner.clone()));
        let (state_tx, mut state_rx) = dialogs.new_dialog_state_channel();
        let addr = endpoint.get_addrs().first().cloned().ok_or("No local SIP address")?;
        let mut contact_params = vec![];
        if account.transport == Transport::Tcp {
            contact_params.push(rsip::Param::Transport(rsip::Transport::Tcp));
        }
        let contact = Uri {
            scheme: Some(rsip::Scheme::Sip),
            auth: Some(rsip::Auth { user: account.user.trim().to_string(), password: None }),
            host_with_port: addr.addr.clone(),
            params: contact_params,
            headers: vec![],
        };
        let domain = if server.is_empty() { addr.addr.to_string() } else { server.clone() };
        let aor = Uri::try_from(format!("sip:{}@{}", account.user.trim(), domain)).map_err(|e| format!("Bad server address ({e})"))?;
        let credential = Credential {
            username: account.user.trim().to_string(),
            password: account.password.clone(),
            realm: None,
            auth_username: Some(account.auth_user.trim().to_string()).filter(|s| !s.is_empty()),
        };
        let registrar = if server.is_empty() {
            None
        } else {
            let mut r = format!("sip:{server}");
            if account.transport == Transport::Tcp {
                r.push_str(";transport=tcp");
            }
            Some(Uri::try_from(r).map_err(|e| format!("Bad server address ({e})"))?)
        };
        let gen = self.next_stack;
        self.next_stack += 1;

        tokio::spawn(async move {
            let _ = endpoint.serve().await;
        });
        tokio::spawn(incoming_loop(dialogs.clone(), incoming, state_tx.clone(), contact.clone(), self.tx.clone(), gen));
        let tx = self.tx.clone();
        tokio::spawn(async move {
            while let Some(s) = state_rx.recv().await {
                if tx.send(Internal::Dialog(gen, s)).is_err() {
                    break;
                }
            }
        });
        if let Some(r) = registrar.clone() {
            let expires = if account.expires == 0 { DEFAULT_EXPIRES } else { account.expires };
            tokio::spawn(reg_loop(inner.clone(), r, credential.clone(), expires, cancel.clone(), self.tx.clone(), gen));
        }
        self.stack = Some(Stack {
            gen,
            cancel,
            inner,
            dialogs,
            state_tx,
            contact,
            aor,
            credential,
            local_ip,
            domain,
            transport: account.transport,
            registrar,
            account,
        });
        self.start_watch();
        Ok(())
    }

    /// (Re)subscribes to every watched extension on the current account.
    fn start_watch(&mut self) {
        if let Some(c) = self.watch_cancel.take() {
            c.cancel();
        }
        let old = std::mem::take(&mut self.presence);
        self.presence = self.watch.iter().map(|e| (e.clone(), old.iter().find(|(o, _)| o == e).map(|(_, p)| *p).unwrap_or_default())).collect();
        self.watch_calls.clear();
        let Some(s) = self.stack.as_ref() else { return };
        if s.registrar.is_none() {
            return; // no PBX to ask
        }
        let cancel = s.cancel.child_token();
        for ext in &self.watch {
            let Ok(target) = s.target_uri(ext) else { continue };
            let call_id = format!("blf-{:x}-{}", random_u64(), ext.chars().filter(char::is_ascii_alphanumeric).collect::<String>());
            self.watch_calls.push((call_id.clone(), ext.clone()));
            let sub = crate::presence::Sub {
                inner: s.inner.clone(),
                aor: s.aor.clone(),
                contact: s.contact.clone(),
                credential: s.credential.clone(),
                target,
                call_id,
                stack: s.gen,
            };
            tokio::spawn(crate::presence::watch_loop(sub, cancel.clone(), self.tx.clone()));
        }
        self.watch_cancel = Some(cancel);
    }

    async fn sign_out(&mut self) {
        for i in 0..LINES {
            if self.lines[i].state != LineState::Idle {
                self.hangup(i, Some("Signed out".into()));
            }
        }
        if let Some(c) = self.watch_cancel.take() {
            c.cancel();
            // Let the unsubscribes leave before the transport closes.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        for p in self.presence.iter_mut() {
            p.1 = Presence::Unknown;
        }
        if let Some(s) = self.stack.take() {
            if let Some(r) = s.registrar.clone() {
                let mut reg = Registration::new(s.inner.clone(), Some(s.credential.clone()));
                let _ = tokio::time::timeout(Duration::from_secs(3), reg.register(r, Some(0))).await;
            }
            // Give the BYEs a moment to leave before the transport closes.
            tokio::time::sleep(Duration::from_millis(300)).await;
            s.cancel.cancel();
        }
        self.reg = RegState::Off;
        self.reg_text = "Not signed in".into();
    }

    // -----------------------------------------------------------------------------------------------------------
    // Calls
    // -----------------------------------------------------------------------------------------------------------

    async fn bind_rtp(&self) -> Result<(tokio::net::UdpSocket, sdp::Local), String> {
        let ip = self.stack.as_ref().map(|s| s.local_ip).ok_or("Sign in first")?;
        let socket = tokio::net::UdpSocket::bind(SocketAddr::new(ip, 0)).await.map_err(|e| format!("Cannot open an audio port ({e})"))?;
        let port = socket.local_addr().map_err(|e| e.to_string())?.port();
        Ok((socket, sdp::Local { ip, port, session_id: random_u64(), version: 1 }))
    }

    /// Calls `target` on line `i`; false when it could not even start.
    async fn dial(&mut self, i: usize, target: String) -> bool {
        if self.lines[i].state != LineState::Idle {
            self.say(format!("Line {} is busy", i + 1));
            return false;
        }
        let Some(stack) = self.stack.as_ref() else {
            self.say("Sign in first (Account)");
            return false;
        };
        let uri = match stack.target_uri(&target) {
            Ok(u) => u,
            Err(e) => {
                self.say(e);
                return false;
            }
        };
        let (socket, local) = match self.bind_rtp().await {
            Ok(v) => v,
            Err(e) => {
                self.say(e);
                return false;
            }
        };
        let stack = self.stack.as_ref().expect("checked above");
        let offer = sdp::build(&local, &sdp::offer_codecs(stack.account.opus), &sdp::OFFER_DTMF, SdpDir::SendRecv);
        let display = stack.account.display_name.trim().to_string();
        let opt = InviteOption {
            caller: stack.aor.clone(),
            callee: uri.clone(),
            contact: stack.contact.clone(),
            credential: Some(stack.credential.clone()),
            offer: Some(offer.into_bytes()),
            content_type: Some("application/sdp".into()),
            caller_display_name: (!display.is_empty()).then_some(display),
            ..Default::default()
        };
        let (dialog, handle) = match stack.dialogs.do_invite_async(opt, stack.state_tx.clone()) {
            Ok(v) => v,
            Err(e) => {
                self.say(format!("Call failed: {e}"));
                return false;
            }
        };
        self.hold_others(i);
        let gen = self.new_gen();
        self.lines[i] = Line {
            gen,
            state: LineState::Calling,
            call_id: dialog.id().call_id.clone(),
            dialog: Some(dialog),
            remote: target.trim().to_string(),
            target: Some(uri),
            rtp: Some(socket),
            local: Some(local),
            ..Default::default()
        };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = match handle.await {
                Ok(Ok(v)) => Ok(v),
                Ok(Err(e)) => Err(e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            let _ = tx.send(Internal::InviteDone { line: i, gen, result });
        });
        true
    }

    fn apply_media_flags(&mut self, i: usize) {
        let l = &self.lines[i];
        let send = !l.local_hold && matches!(l.remote_offer_dir, SdpDir::SendRecv | SdpDir::RecvOnly) && l.state == LineState::Connected;
        let play = !l.local_hold && matches!(l.remote_offer_dir, SdpDir::SendRecv | SdpDir::SendOnly) && l.state == LineState::Connected;
        let conf = l.conf;
        let mut m = self.media();
        if let Some(lm) = m.line(i) {
            lm.send = send;
            lm.play = play;
            lm.conf = conf;
        }
    }

    fn invite_done(&mut self, i: usize, gen: u64, result: Result<(DialogId, Option<rsip::Response>), String>) {
        if self.lines[i].gen != gen || self.lines[i].state != LineState::Calling {
            return;
        }
        match result {
            Ok((id, Some(resp))) if resp.status_code.kind() == StatusCodeKind::Successful => {
                let body = String::from_utf8_lossy(resp.body()).to_string();
                let Some(r) = sdp::parse(&body).filter(|r| r.codec().is_some()) else {
                    self.hangup(i, Some("No common voice format".into()));
                    return;
                };
                let codec = r.codec().unwrap_or(Codec::PCMU);
                let dtmf = r.dtmf_for(codec);
                let l = &mut self.lines[i];
                l.call_id = id.call_id.clone();
                l.state = LineState::Connected;
                l.ringing = false;
                l.answered = Some(Instant::now());
                l.codec = codec;
                l.dtmf_pt = dtmf;
                l.remote_offer_dir = r.direction;
                if l.media_on {
                    media::update_remote(&self.media, i, r.addr, codec, dtmf);
                } else if let Some(sock) = l.rtp.take() {
                    l.media_on = true;
                    media::start_line(&self.media, i, sock, r.addr, codec, dtmf);
                }
                self.apply_media_flags(i);
            }
            Ok((_, Some(resp))) => self.end_line(i, Some(status_text(&resp.status_code))),
            Ok((_, None)) => self.end_line(i, Some("No answer".into())),
            Err(e) => self.end_line(i, Some(format!("Call failed: {e}"))),
        }
    }

    async fn incoming_call(&mut self, d: InviteDialog) {
        let req = d.initial_request();
        let (number, name) = identity(&req);
        let offer = sdp::parse(&String::from_utf8_lossy(req.body()));
        if self.dnd {
            let _ = d.reject(Some(StatusCode::BusyHere), Some("Do Not Disturb".into()));
            self.add_history(number, name, Direction::Declined, 0, 0, "DND was on".into());
            return;
        }
        let Some(i) = self.lines.iter().position(|l| l.state == LineState::Idle) else {
            let _ = d.reject(Some(StatusCode::BusyHere), None);
            self.add_history(number, name, Direction::Missed, 0, 0, "All lines busy".into());
            return;
        };
        let opus = self.account.as_ref().is_none_or(|a| a.opus);
        let Some(offer) = offer.filter(|o| o.pick(opus).is_some()) else {
            let _ = d.reject(Some(StatusCode::NotAcceptableHere), None);
            self.add_history(number, name, Direction::Missed, 0, 0, "No common voice format".into());
            return;
        };
        let _ = d.ringing(None, None);
        let gen = self.new_gen();
        let who = if name.is_empty() { number.clone() } else { format!("{name} ({number})") };
        self.lines[i] = Line {
            gen,
            state: LineState::Ringing,
            call_id: d.id().call_id.clone(),
            dialog: Some(d),
            remote: number,
            remote_name: name,
            incoming: true,
            rang: Some(Instant::now()),
            offer: Some(offer),
            ..Default::default()
        };
        self.say(format!("Incoming call from {who} on line {}", i + 1));
        if self.auto_answer {
            let tx = self.tx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(AUTO_ANSWER_AFTER).await;
                let _ = tx.send(Internal::AutoAnswer { line: i, gen });
            });
        }
    }

    async fn answer(&mut self, i: usize) {
        if self.lines[i].state != LineState::Ringing {
            return;
        }
        let (Some(offer), Some(d)) = (self.lines[i].offer.clone(), self.lines[i].dialog.clone()) else { return };
        let (socket, local) = match self.bind_rtp().await {
            Ok(v) => v,
            Err(e) => {
                self.say(e);
                return;
            }
        };
        let opus = self.account.as_ref().is_none_or(|a| a.opus);
        let codec = offer.pick(opus).unwrap_or(Codec::PCMU);
        let dtmf = offer.dtmf_for(codec);
        let dir = offer.direction.answer_to(false);
        let body = sdp::build(&local, &[codec], &dtmf_list(codec, dtmf), dir);
        if let Err(e) = d.accept(Some(sdp_header()), Some(body.into_bytes())) {
            self.end_line(i, Some(format!("Could not answer: {e}")));
            return;
        }
        let others_talking = self.lines.iter().enumerate().any(|(j, l)| j != i && matches!(l.state, LineState::Connected | LineState::Held));
        let join = self.auto_conference && others_talking;
        if !join {
            self.hold_others(i);
        }
        let l = &mut self.lines[i];
        l.state = LineState::Connected;
        l.answered = Some(Instant::now());
        l.ring_secs = l.rang.map(|t| t.elapsed().as_secs() as u32).unwrap_or(0);
        l.codec = codec;
        l.dtmf_pt = dtmf;
        l.remote_offer_dir = offer.direction;
        l.local = Some(local);
        l.media_on = true;
        media::start_line(&self.media, i, socket, offer.addr, codec, dtmf);
        self.apply_media_flags(i);
        if join {
            self.conference();
        }
    }

    /// Ends the call on line `i` (BYE / CANCEL / decline) and writes it to the history.
    fn hangup(&mut self, i: usize, note: Option<String>) {
        let state = self.lines[i].state;
        let Some(d) = self.lines[i].dialog.clone() else {
            if state != LineState::Idle {
                self.end_line(i, note);
            }
            return;
        };
        match state {
            LineState::Idle => return,
            LineState::Ringing => {
                let _ = d.reject(Some(StatusCode::BusyHere), Some("Declined".into()));
                self.lines[i].declined = true;
            }
            _ => {
                tokio::spawn(async move {
                    let _ = d.hangup().await;
                });
            }
        }
        let note = note.or_else(|| match state {
            LineState::Calling => Some("Cancelled".into()),
            _ => None,
        });
        self.end_line(i, note);
    }

    fn end_line(&mut self, i: usize, note: Option<String>) {
        let rec = {
            let mut m = self.media();
            let r = m.stop_recording(i);
            m.stop(i);
            r
        };
        let l = std::mem::take(&mut self.lines[i]);
        if let (Some(d), Some(s)) = (l.dialog.as_ref(), self.stack.as_ref()) {
            s.dialogs.remove_dialog(&d.id());
        }
        let direction = match (l.incoming, l.answered) {
            (true, None) if l.declined => Direction::Declined,
            (true, None) => Direction::Missed,
            (true, Some(_)) => Direction::Incoming,
            (false, _) => Direction::Outgoing,
        };
        let ring_secs = if l.answered.is_some() { l.ring_secs } else { l.rang.map(|t| t.elapsed().as_secs() as u32).unwrap_or(0) };
        let secs = l.answered.map(|t| t.elapsed().as_secs() as u32).unwrap_or(0);
        let mut note = note.unwrap_or_default();
        if let Some(p) = rec {
            let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            note = if note.is_empty() { format!("Recorded: {name}") } else { format!("{note} \u{00B7} Recorded: {name}") };
        }
        if !note.is_empty() && l.answered.is_none() && !l.incoming {
            self.say(format!("Line {}: {note}", i + 1));
        }
        self.add_history(l.remote, l.remote_name, direction, secs, ring_secs, note);
        if let Some(h) = self.history.first_mut() {
            h.they_ended = l.they_ended;
        }
        if l.conf && self.lines.iter().filter(|x| x.conf).count() < 2 {
            for j in 0..LINES {
                self.lines[j].conf = false;
                self.apply_media_flags(j);
            }
        }
        // A consultation call that ended without the transfer: back to the caller.
        if let Some(orig) = l.consult_of {
            if self.lines[orig].state == LineState::Held && !self.lines.iter().any(|x| x.state == LineState::Connected) {
                self.hold(orig, false);
            }
        }
        // The caller of an attended transfer left: the consultation becomes an ordinary call.
        for j in 0..LINES {
            if self.lines[j].consult_of == Some(i) {
                self.lines[j].consult_of = None;
            }
        }
    }

    fn add_history(&mut self, number: String, name: String, direction: Direction, secs: u32, ring_secs: u32, note: String) {
        let id = self.next_record;
        self.next_record += 1;
        self.history.insert(0, CallRecord { id, number, name, direction, at_secs: now_secs(), secs, ring_secs, note, they_ended: false });
        self.history.truncate(HISTORY_MAX);
    }

    fn reinvite(&mut self, i: usize) {
        let l = &mut self.lines[i];
        let (Some(d), Some(local)) = (l.dialog.clone(), l.local.as_mut()) else { return };
        local.version += 1;
        let dir = match (l.local_hold, l.remote_offer_dir != SdpDir::SendRecv) {
            (true, true) => SdpDir::Inactive,
            (true, false) => SdpDir::SendOnly,
            (false, true) => SdpDir::RecvOnly,
            (false, false) => SdpDir::SendRecv,
        };
        let body = sdp::build(local, &[l.codec], &dtmf_list(l.codec, l.dtmf_pt), dir);
        let (tx, gen) = (self.tx.clone(), l.gen);
        tokio::spawn(async move {
            let answer = match d.reinvite(Some(sdp_header()), Some(body.into_bytes())).await {
                Ok(Some(resp)) if resp.status_code.kind() == StatusCodeKind::Successful => Some(String::from_utf8_lossy(resp.body()).to_string()),
                _ => None,
            };
            let _ = tx.send(Internal::HoldDone { line: i, gen, answer });
        });
    }

    fn hold(&mut self, i: usize, on: bool) {
        let l = &mut self.lines[i];
        if !matches!(l.state, LineState::Connected | LineState::Held) || l.local_hold == on {
            return;
        }
        l.local_hold = on;
        l.state = if on { LineState::Held } else { LineState::Connected };
        if on && l.conf {
            l.conf = false;
        }
        self.apply_media_flags(i);
        self.reinvite(i);
    }

    /// Everything else that is talking goes on hold (conference members stay with a conference line).
    fn hold_others(&mut self, keep: usize) {
        let keep_conf = self.lines[keep].conf;
        for j in 0..LINES {
            if j != keep && self.lines[j].state == LineState::Connected && !(keep_conf && self.lines[j].conf) {
                self.hold(j, true);
            }
        }
    }

    fn focus(&mut self, i: usize) {
        self.hold_others(i);
        if self.lines[i].state == LineState::Held {
            self.hold(i, false);
        }
    }

    fn conference(&mut self) {
        let members: Vec<usize> = (0..LINES).filter(|&j| matches!(self.lines[j].state, LineState::Connected | LineState::Held)).collect();
        if members.len() < 2 {
            self.say("Conference needs two calls: call a second line, then press Conference");
            return;
        }
        for &j in &members {
            if self.lines[j].state == LineState::Held {
                self.hold(j, false);
            }
            self.lines[j].conf = true;
            self.apply_media_flags(j);
        }
        self.say(format!("Conference: {} calls joined", members.len()));
    }

    fn transfer(&mut self, i: usize, target: String) {
        if !matches!(self.lines[i].state, LineState::Connected | LineState::Held) {
            self.say("Transfer works during a call");
            return;
        }
        let Some(stack) = self.stack.as_ref() else { return };
        let uri = match stack.target_uri(&target) {
            Ok(u) => u,
            Err(e) => {
                self.say(e);
                return;
            }
        };
        let Some(d) = self.lines[i].dialog.clone() else { return };
        let l = &mut self.lines[i];
        l.transferring = true;
        l.transfer_to = target.trim().to_string();
        let (tx, gen) = (self.tx.clone(), l.gen);
        tokio::spawn(async move {
            let result = match d.refer(uri, None, None).await {
                Ok(Some(resp)) if resp.status_code.kind() == StatusCodeKind::Successful => Ok(()),
                Ok(Some(resp)) => Err(status_text(&resp.status_code)),
                Ok(None) => Err("the call is not connected".into()),
                Err(e) => Err(e.to_string()),
            };
            let _ = tx.send(Internal::ReferDone { line: i, gen, result });
        });
    }

    /// "Talk first": the caller on `i` waits on hold while `target` is called on a free line.
    async fn consult(&mut self, i: usize, target: String) {
        if !matches!(self.lines[i].state, LineState::Connected | LineState::Held) {
            self.say("Transfer works during a call");
            return;
        }
        if let Some(c) = (0..LINES).find(|&j| self.lines[j].consult_of == Some(i)) {
            self.say(format!("Already talking to {} about this caller", self.lines[c].remote));
            return;
        }
        let Some(free) = self.lines.iter().position(|l| l.state == LineState::Idle) else {
            self.say("No free line for the consultation call");
            return;
        };
        if self.lines[i].state == LineState::Connected {
            self.hold(i, true);
        }
        if self.dial(free, target).await {
            self.lines[free].consult_of = Some(i);
        }
    }

    /// Hands the caller on `i` to the colleague on its consultation line (REFER with Replaces).
    fn complete_transfer(&mut self, i: usize) {
        let Some(c) = (0..LINES).find(|&j| self.lines[j].consult_of == Some(i)) else {
            self.say("Call the colleague first (Talk first)");
            return;
        };
        if !matches!(self.lines[c].state, LineState::Connected | LineState::Held) {
            self.say("Wait until the colleague answers, or use Transfer now");
            return;
        }
        let (Some(cd), Some(target), Some(d)) = (self.lines[c].dialog.as_ref(), self.lines[c].target.clone(), self.lines[i].dialog.clone()) else {
            return;
        };
        let refer_to = replaces_refer_to(&target, &cd.id());
        let to = self.lines[c].remote.clone();
        let l = &mut self.lines[i];
        l.transferring = true;
        l.transfer_to = to;
        let (tx, gen) = (self.tx.clone(), l.gen);
        tokio::spawn(async move {
            let result = match d.refer(rsip::ReferTo::new(refer_to), None, None).await {
                Ok(Some(resp)) if resp.status_code.kind() == StatusCodeKind::Successful => Ok(()),
                Ok(Some(resp)) => Err(status_text(&resp.status_code)),
                Ok(None) => Err("the call is not connected".into()),
                Err(e) => Err(e.to_string()),
            };
            let _ = tx.send(Internal::ReferDone { line: i, gen, result });
        });
    }

    /// The colleague cannot take the call: end the consultation and go back to the caller on `i`.
    fn cancel_consult(&mut self, i: usize) {
        if let Some(c) = (0..LINES).find(|&j| self.lines[j].consult_of == Some(i)) {
            self.lines[c].consult_of = None;
            self.hangup(c, Some("Consultation ended".into()));
        }
        if self.lines[i].state == LineState::Held {
            self.focus(i);
        }
    }

    fn dtmf(&mut self, i: usize, digit: char) {
        if self.lines[i].state != LineState::Connected {
            return;
        }
        if self.media().queue_dtmf(i, digit) {
            return;
        }
        // No telephone-event on this call: SIP INFO (what most PBXs accept instead).
        let Some(d) = self.lines[i].dialog.clone() else { return };
        tokio::spawn(async move {
            let body = format!("Signal={digit}\r\nDuration=160\r\n");
            let _ = d.info(Some(vec![Header::ContentType("application/dtmf-relay".into())]), Some(body.into_bytes())).await;
        });
    }

    fn record(&mut self, i: usize, on: bool) {
        if !matches!(self.lines[i].state, LineState::Connected | LineState::Held) {
            self.say("Record works during a call");
            return;
        }
        if on == self.lines[i].recording {
            return;
        }
        if on {
            let who: String = self.lines[i].remote.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '_')).take(32).collect();
            let path = self.recordings.join(format!("phone_{}_line{}_{}.wav", stamp(now_secs()), i + 1, who));
            let r = self.media().start_recording(i, path);
            match r {
                Ok(()) => self.lines[i].recording = true,
                Err(e) => self.say(format!("Cannot record: {e}")),
            }
        } else {
            let p = self.media().stop_recording(i);
            self.lines[i].recording = false;
            if let Some(p) = p {
                self.say(format!("Saved {}", p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()));
            }
        }
    }

    // -----------------------------------------------------------------------------------------------------------
    // SIP events
    // -----------------------------------------------------------------------------------------------------------

    async fn on_dialog(&mut self, st: DialogState) {
        match st {
            DialogState::Calling(id) => {
                if self.line_by_call(&id.call_id).is_some() {
                    return;
                }
                let d = self.stack.as_ref().and_then(|s| s.dialogs.get_dialog(&id));
                if let Some(Dialog::Invite(d)) = d {
                    if d.role() == TransactionRole::Server {
                        self.incoming_call(d).await;
                    }
                }
            }
            DialogState::Early(id, resp) => {
                let Some(i) = self.line_by_call(&id.call_id) else { return };
                self.lines[i].ringing = true;
                // 183 with SDP: play the server's ringback / announcement.
                let body = String::from_utf8_lossy(resp.body()).to_string();
                if !self.lines[i].media_on {
                    if let Some(r) = sdp::parse(&body).filter(|r| r.codec().is_some()) {
                        if let Some(sock) = self.lines[i].rtp.take() {
                            let codec = r.codec().unwrap_or(Codec::PCMU);
                            self.lines[i].media_on = true;
                            self.lines[i].codec = codec;
                            media::start_line(&self.media, i, sock, r.addr, codec, r.dtmf_for(codec));
                            let mut m = self.media();
                            if let Some(lm) = m.line(i) {
                                lm.send = false;
                                lm.play = true;
                            }
                        }
                    }
                }
            }
            DialogState::Terminated(id, reason) => {
                if let Some(s) = self.stack.as_ref() {
                    s.dialogs.remove_dialog(&id);
                }
                let Some(i) = self.line_by_call(&id.call_id) else { return };
                self.lines[i].they_ended = matches!(reason, TerminatedReason::UacBye | TerminatedReason::UasBye | TerminatedReason::UacCancel);
                let l = &self.lines[i];
                let note = match reason {
                    TerminatedReason::Timeout => Some("No answer".to_string()),
                    TerminatedReason::UacCancel => Some(if l.incoming { "Caller hung up".into() } else { "Cancelled".into() }),
                    TerminatedReason::UacBye | TerminatedReason::UasBye => {
                        if l.transferring {
                            Some(format!("Transferred to {}", l.transfer_to))
                        } else {
                            None
                        }
                    }
                    TerminatedReason::UacBusy | TerminatedReason::UasBusy => Some("Busy".into()),
                    TerminatedReason::UasDecline => Some("Declined".into()),
                    TerminatedReason::ProxyAuthRequired => Some("Wrong username or password".into()),
                    TerminatedReason::ProxyError(c) | TerminatedReason::UacOther(c) | TerminatedReason::UasOther(c) => Some(status_text(&c)),
                };
                self.end_line(i, note);
            }
            DialogState::Updated(id, req, handle) => self.on_update(id, req, handle).await,
            DialogState::Notify(id, req, handle) => {
                let _ = handle.reply(StatusCode::OK).await;
                let Some(i) = self.line_by_call(&id.call_id) else { return };
                if !self.lines[i].transferring {
                    return;
                }
                let body = String::from_utf8_lossy(&req.body).to_string();
                let code: Option<u16> = body.split_whitespace().nth(1).and_then(|c| c.parse().ok());
                match code {
                    Some(200..=299) => self.transfer_succeeded(i),
                    Some(300..=699) => {
                        self.lines[i].transferring = false;
                        self.say(format!("Transfer failed ({})", code.unwrap_or(0)));
                    }
                    _ => {}
                }
            }
            DialogState::Refer(_, _, handle) => {
                let _ = handle.reply(StatusCode::Decline).await;
            }
            DialogState::Info(_, _, h) | DialogState::Options(_, _, h) | DialogState::Message(_, _, h) | DialogState::Publish(_, _, h) => {
                let _ = h.reply(StatusCode::OK).await;
            }
            _ => {}
        }
    }

    /// re-INVITE / UPDATE from the other side: their hold, or their media moved.
    async fn on_update(&mut self, id: DialogId, req: rsip::Request, handle: TransactionHandle) {
        let Some(i) = self.line_by_call(&id.call_id) else {
            let _ = handle.reply(StatusCode::OK).await;
            return;
        };
        if !matches!(req.method, Method::Invite | Method::Update) {
            let _ = handle.reply(StatusCode::OK).await;
            return;
        }
        let body = String::from_utf8_lossy(&req.body).to_string();
        if let Some(r) = sdp::parse(&body) {
            let l = &mut self.lines[i];
            let codec = r.keep_or_pick(l.codec);
            l.codec = codec;
            l.dtmf_pt = r.dtmf_for(codec).or(l.dtmf_pt);
            let was_held = l.remote_offer_dir != SdpDir::SendRecv;
            l.remote_offer_dir = r.direction;
            let now_held = r.direction != SdpDir::SendRecv;
            if was_held != now_held {
                let n = i + 1;
                self.say(if now_held { format!("Line {n}: the other side put you on hold") } else { format!("Line {n}: back from hold") });
            }
            media::update_remote(&self.media, i, r.addr, codec, self.lines[i].dtmf_pt);
            self.apply_media_flags(i);
        }
        let l = &mut self.lines[i];
        let dir = l.remote_offer_dir.answer_to(l.local_hold);
        let Some(local) = l.local.as_mut() else {
            let _ = handle.reply(StatusCode::OK).await;
            return;
        };
        local.version += 1;
        let answer = sdp::build(local, &[l.codec], &dtmf_list(l.codec, l.dtmf_pt), dir);
        let _ = handle.respond(StatusCode::OK, Some(sdp_header()), Some(answer.into_bytes())).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_caller_identity() {
        let raw = "INVITE sip:1001@10.0.0.9 SIP/2.0\r\nVia: SIP/2.0/UDP 10.0.0.5:5060;branch=z9hG4bK1\r\nFrom: \"Front Desk\" <sip:2002@10.0.0.5>;tag=a1\r\nTo: <sip:1001@10.0.0.9>\r\nCall-ID: x1\r\nCSeq: 1 INVITE\r\nContent-Length: 0\r\n\r\n";
        let req = rsip::Request::try_from(raw).expect("parses");
        assert_eq!(identity(&req), ("2002".to_string(), "Front Desk".to_string()));
    }

    #[test]
    fn replaces_names_the_consultation_call() {
        let target = Uri::try_from("sip:2001@pbx.example").unwrap();
        let id = DialogId { call_id: "abc@10.0.0.5".into(), local_tag: "me1".into(), remote_tag: "them2".into() };
        assert_eq!(replaces_refer_to(&target, &id), "<sip:2001@pbx.example?Replaces=abc%4010.0.0.5%3Bto-tag%3Dthem2%3Bfrom-tag%3Dme1>");
    }

    #[test]
    fn stamps_dates() {
        assert_eq!(stamp(0), "1970-01-01_00-00-00");
        assert_eq!(stamp(1_796_731_402), "2026-12-08_12-03-22");
    }
}
