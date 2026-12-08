//! ClearSpeak's built-in softphone.
//!
//! - SIP account (register with digest authentication, keep it registered), UDP or TCP.
//! - Six lines: call, answer, decline, hang up, hold / resume, blind transfer, conference (mixed on this PC),
//!   keypad tones (RFC 4733, or SIP INFO when the other side has no telephone-event), recording (stereo WAV:
//!   left = agent, right = caller), mute, mic / speaker volume, do not disturb, auto answer, auto conference.
//! - Audio: G.711 (PCMU / PCMA). The microphone comes from the engine after noise removal and accent conversion
//!   ([`feed_mic`]); the callers go to the speaker ring the app gives with [`Phone::set_speaker`].
//!
//! [`Phone::start`] runs everything on its own small Tokio runtime thread; the app sends [`Command`]s and reads a
//! [`Snapshot`] (both serde, so the engine can pass them to the window over its pipe).

pub mod g711;
pub mod media;
pub mod resample;
pub mod sdp;
mod core;

use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub use media::{feed_mic, mic_wanted};

pub const LINES: usize = 6;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Transport {
    #[default]
    Udp,
    Tcp,
    /// Not available yet (needs the TLS feature of the SIP library); signing in says so.
    Tls,
}

impl Transport {
    pub const ALL: [Transport; 3] = [Transport::Udp, Transport::Tcp, Transport::Tls];
    pub const fn label(self) -> &'static str {
        match self {
            Transport::Udp => "UDP",
            Transport::Tcp => "TCP",
            Transport::Tls => "TLS",
        }
    }
}

/// The phone account. `server` empty = no registration (direct calls to `sip:user@host:port` only).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Account {
    pub display_name: String,
    /// Extension or SIP user (the user part of sip:user@server).
    pub user: String,
    /// Authentication name when the PBX gives a different one (3CX "Authentication ID"); empty = `user`.
    pub auth_user: String,
    pub password: String,
    /// Registrar / domain, `host` or `host:port`.
    pub server: String,
    /// Send everything through this proxy instead of `server` (optional, `host:port`).
    pub outbound_proxy: String,
    pub transport: Transport,
    /// Local SIP port; 0 = any free port.
    pub local_port: u16,
    /// Registration lifetime asked for, seconds (0 = 300).
    pub expires: u32,
    /// Use this local address instead of finding the one that reaches the server.
    pub local_ip: Option<IpAddr>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Command {
    SignIn(Account),
    SignOut,
    /// Call `target` (an extension, a number, or user@host) on `line`.
    Dial { line: usize, target: String },
    Answer { line: usize },
    /// Hang up, cancel a call that is still ringing out, or decline an incoming call.
    Hangup { line: usize },
    Hold { line: usize, on: bool },
    /// Make `line` the one you talk on: the others go on hold (conference members stay together).
    Focus { line: usize },
    /// Blind transfer of `line` to `target`.
    Transfer { line: usize, target: String },
    Dtmf { line: usize, digit: char },
    /// Join every call (talking or on hold) into one conference.
    Conference,
    Record { line: usize, on: bool },
    SetDnd(bool),
    SetAutoAnswer(bool),
    SetAutoConference(bool),
    Mute(bool),
    /// 0.0 ..= 2.0 (1.0 = as is).
    MicGain(f32),
    SpeakerGain(f32),
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RegState {
    #[default]
    Off,
    SigningIn,
    On,
    Failed,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LineState {
    #[default]
    Idle,
    /// Outgoing, not answered yet (`LineSnap::ringing`: the other phone rings).
    Calling,
    /// Incoming, not answered yet.
    Ringing,
    Connected,
    /// On hold by us.
    Held,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct LineSnap {
    pub state: LineState,
    /// Number / user of the other side.
    pub remote: String,
    /// Their display name, if they sent one.
    pub remote_name: String,
    pub incoming: bool,
    /// Outgoing call: the other phone is ringing (180 / 183).
    pub ringing: bool,
    pub connected_secs: u32,
    /// The other side put us on hold.
    pub remote_hold: bool,
    pub conf: bool,
    pub recording: bool,
    /// Blind transfer sent, waiting for it to complete.
    pub transferring: bool,
    pub rx_packets: u64,
    pub tx_packets: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Outgoing,
    Incoming,
    Missed,
}

/// One finished call (newest first in [`Snapshot::history`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CallRecord {
    /// Grows by one per call, so the window can tell new ones.
    pub id: u64,
    pub number: String,
    pub name: String,
    pub direction: Direction,
    /// Unix seconds when it ended.
    pub at_secs: u64,
    /// Talk time; 0 if never answered.
    pub secs: u32,
    /// "Busy", "Declined", "Transferred to 1002", "No answer", a recording file...
    pub note: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Snapshot {
    pub reg: RegState,
    /// "Signed in as 1001@pbx.local", or why not.
    pub reg_text: String,
    pub user: String,
    pub lines: Vec<LineSnap>,
    pub dnd: bool,
    pub auto_answer: bool,
    pub auto_conference: bool,
    pub muted: bool,
    pub mic_gain: f32,
    pub speaker_gain: f32,
    /// The last 50 finished calls, newest first.
    pub history: Vec<CallRecord>,
    /// Short messages for the display ("Busy", "Transfer failed"...), with a number so each is shown once.
    pub note: Option<(u64, String)>,
}

impl Snapshot {
    pub fn any_call(&self) -> bool {
        self.lines.iter().any(|l| l.state != LineState::Idle)
    }

    pub fn talking(&self) -> bool {
        self.lines.iter().any(|l| l.state == LineState::Connected)
    }
}

/// The running phone. Dropping it stops the runtime (calls end without BYE; sign out first to be polite).
pub struct Phone {
    tx: tokio::sync::mpsc::UnboundedSender<core::Internal>,
    snap: Arc<Mutex<Snapshot>>,
    media: media::MediaRef,
    _thread: std::thread::JoinHandle<()>,
}

impl Phone {
    /// Starts the phone (signed out). Recordings go to `recordings_dir`.
    pub fn start(recordings_dir: PathBuf) -> std::io::Result<Phone> {
        let snap = Arc::new(Mutex::new(Snapshot {
            lines: vec![LineSnap::default(); LINES],
            mic_gain: 1.0,
            speaker_gain: 1.0,
            ..Default::default()
        }));
        let media = media::Media::new();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("sip-phone").enable_all().build()?;
        let (snap2, media2, tx2) = (snap.clone(), media.clone(), tx.clone());
        let thread = std::thread::Builder::new().name("sip-phone".into()).spawn(move || {
            rt.block_on(async move {
                tokio::spawn(media::mixer_loop(media2.clone()));
                core::Core::new(snap2, media2, tx2, recordings_dir).run(rx).await;
            });
        })?;
        Ok(Phone { tx, snap, media, _thread: thread })
    }

    pub fn send(&self, c: Command) {
        let _ = self.tx.send(core::Internal::Cmd(c));
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snap.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Where the callers' voices go (48 kHz mono). `None` while no call needs the speaker.
    pub fn set_speaker(&self, p: Option<dsp_core::Producer<f32>>) {
        self.media.lock().unwrap_or_else(|e| e.into_inner()).set_speaker(p);
    }

    /// A call is live: the app should give a speaker ring (and keep feeding the microphone).
    pub fn wants_speaker(&self) -> bool {
        self.media.lock().unwrap_or_else(|e| e.into_inner()).live()
    }

    /// Tests: replace the microphone with a fixed 8 kHz signal, and read what the speaker got.
    #[doc(hidden)]
    pub fn test_media(&self) -> media::MediaRef {
        self.media.clone()
    }
}
