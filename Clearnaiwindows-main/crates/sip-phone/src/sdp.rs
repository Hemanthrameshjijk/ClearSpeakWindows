//! The few lines of SDP a voice call needs: our offer / answer, and reading the other side's.
//!
//! Codecs: Opus (48 kHz, its payload number is whatever the offer gave it) and G.711 PCMU / PCMA (fixed numbers 0 / 8).
//! Keypad tones (RFC 4733 telephone-event) come at the codec's clock: 8 kHz with G.711, 48 kHz with Opus.

use crate::g711::{PT_PCMA, PT_PCMU};
use std::net::{IpAddr, SocketAddr};

/// telephone-event at 8 kHz (G.711 calls).
pub const PT_DTMF: u8 = 101;
/// telephone-event at 48 kHz (Opus calls).
pub const PT_DTMF48: u8 = 102;
/// The number our offers give Opus.
pub const PT_OPUS: u8 = 111;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Kind {
    #[default]
    Pcmu,
    Pcma,
    Opus,
}

/// A codec as used on one call: its kind and the payload number this call gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Codec {
    pub pt: u8,
    pub kind: Kind,
}

impl Codec {
    pub const PCMU: Codec = Codec { pt: PT_PCMU, kind: Kind::Pcmu };
    pub const PCMA: Codec = Codec { pt: PT_PCMA, kind: Kind::Pcma };
    pub const OPUS: Codec = Codec { pt: PT_OPUS, kind: Kind::Opus };

    /// RTP clock, Hz.
    pub fn clock(self) -> u32 {
        match self.kind {
            Kind::Opus => 48_000,
            _ => 8_000,
        }
    }

    /// RTP timestamp step of one 20 ms packet.
    pub fn frame_ts(self) -> u32 {
        self.clock() / 50
    }

    pub fn name(self) -> &'static str {
        match self.kind {
            Kind::Pcmu => "G.711 u-law",
            Kind::Pcma => "G.711 A-law",
            Kind::Opus => "Opus",
        }
    }

    fn rtpmap(self) -> String {
        match self.kind {
            Kind::Pcmu => format!("a=rtpmap:{} PCMU/8000\r\n", self.pt),
            Kind::Pcma => format!("a=rtpmap:{} PCMA/8000\r\n", self.pt),
            // Mono voice, forward error correction on (a lost packet is rebuilt from the next one).
            Kind::Opus => format!("a=rtpmap:{pt} opus/48000/2\r\na=fmtp:{pt} minptime=10;useinbandfec=1\r\n", pt = self.pt),
        }
    }
}

/// What we offer: Opus first when allowed, then G.711.
pub fn offer_codecs(opus: bool) -> Vec<Codec> {
    if opus {
        vec![Codec::OPUS, Codec::PCMU, Codec::PCMA]
    } else {
        vec![Codec::PCMU, Codec::PCMA]
    }
}

/// The keypad-tone formats we offer (both clocks; the call uses the one matching its codec).
pub const OFFER_DTMF: [(u8, u32); 2] = [(PT_DTMF, 8_000), (PT_DTMF48, 48_000)];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Direction {
    #[default]
    SendRecv,
    SendOnly,
    RecvOnly,
    Inactive,
}

impl Direction {
    fn attr(self) -> &'static str {
        match self {
            Direction::SendRecv => "sendrecv",
            Direction::SendOnly => "sendonly",
            Direction::RecvOnly => "recvonly",
            Direction::Inactive => "inactive",
        }
    }

    /// What we answer when the other side offers `self` and we want `local` (on hold or not).
    pub fn answer_to(self, local_hold: bool) -> Direction {
        match (self, local_hold) {
            (Direction::Inactive, _) | (Direction::RecvOnly, true) => Direction::Inactive,
            (Direction::SendOnly, _) => {
                if local_hold {
                    Direction::Inactive
                } else {
                    Direction::RecvOnly
                }
            }
            (Direction::RecvOnly, false) => Direction::SendOnly,
            (Direction::SendRecv, true) => Direction::SendOnly,
            (Direction::SendRecv, false) => Direction::SendRecv,
        }
    }

    /// We may send audio.
    pub fn sends(self) -> bool {
        matches!(self, Direction::SendRecv | Direction::SendOnly)
    }
}

/// Our side of the media.
#[derive(Debug, Clone)]
pub struct Local {
    pub ip: IpAddr,
    pub port: u16,
    pub session_id: u64,
    pub version: u64,
}

/// Builds an SDP body. `codecs`: preferred first; `dtmf`: telephone-event (payload, clock) pairs.
pub fn build(local: &Local, codecs: &[Codec], dtmf: &[(u8, u32)], dir: Direction) -> String {
    let ipv = if local.ip.is_ipv6() { "IP6" } else { "IP4" };
    let mut fmts: Vec<String> = codecs.iter().map(|c| c.pt.to_string()).collect();
    fmts.extend(dtmf.iter().map(|(pt, _)| pt.to_string()));
    let mut s = format!(
        "v=0\r\no=ClearSpeak {} {} IN {ipv} {}\r\ns=ClearSpeak\r\nc=IN {ipv} {}\r\nt=0 0\r\nm=audio {} RTP/AVP {}\r\n",
        local.session_id,
        local.version,
        local.ip,
        local.ip,
        local.port,
        fmts.join(" ")
    );
    for c in codecs {
        s.push_str(&c.rtpmap());
    }
    for (pt, clock) in dtmf {
        s.push_str(&format!("a=rtpmap:{pt} telephone-event/{clock}\r\na=fmtp:{pt} 0-16\r\n"));
    }
    s.push_str("a=ptime:20\r\n");
    s.push_str(&format!("a={}\r\n", dir.attr()));
    s
}

/// What the other side said.
#[derive(Debug, Clone, PartialEq)]
pub struct Remote {
    /// Where to send RTP. Port 0 means the stream was refused.
    pub addr: SocketAddr,
    /// The audio codecs offered that we can do, in the other side's order, with their payload numbers.
    pub codecs: Vec<Codec>,
    /// telephone-event at 8 kHz / 48 kHz, if offered.
    pub dtmf8: Option<u8>,
    pub dtmf48: Option<u8>,
    pub direction: Direction,
}

impl Remote {
    /// The first codec listed that we support (and are allowed to use: `opus` false skips Opus).
    pub fn pick(&self, opus: bool) -> Option<Codec> {
        self.codecs.iter().copied().find(|c| opus || c.kind != Kind::Opus)
    }

    /// The first codec listed that we support.
    pub fn codec(&self) -> Option<Codec> {
        self.pick(true)
    }

    /// Keep `current` when they still list its kind (with their number for it), else their first.
    pub fn keep_or_pick(&self, current: Codec) -> Codec {
        self.codecs.iter().copied().find(|c| c.kind == current.kind).or_else(|| self.codec()).unwrap_or(current)
    }

    /// The telephone-event payload that goes with `codec` (its clock).
    pub fn dtmf_for(&self, codec: Codec) -> Option<u8> {
        if codec.clock() == 48_000 {
            self.dtmf48
        } else {
            self.dtmf8
        }
    }
}

pub fn parse(body: &str) -> Option<Remote> {
    let mut session_ip: Option<IpAddr> = None;
    let mut media_ip: Option<IpAddr> = None;
    let mut port: Option<u16> = None;
    let mut fmts: Vec<u8> = Vec::new();
    let mut maps: Vec<(u8, String)> = Vec::new();
    let mut session_dir = Direction::SendRecv;
    let mut media_dir: Option<Direction> = None;
    let mut in_audio = false;
    let mut seen_audio = false;
    for line in body.lines().map(str::trim) {
        let Some((k, v)) = line.split_once('=') else { continue };
        match k {
            "m" => {
                in_audio = false;
                let mut parts = v.split_whitespace();
                if parts.next() == Some("audio") && !seen_audio {
                    seen_audio = true;
                    in_audio = true;
                    port = parts.next().and_then(|p| p.split('/').next()?.parse().ok());
                    let _proto = parts.next();
                    fmts = parts.filter_map(|f| f.parse().ok()).collect();
                }
            }
            "c" => {
                let ip = v.split_whitespace().nth(2).and_then(|a| a.split('/').next()?.parse().ok());
                if in_audio {
                    media_ip = ip;
                } else if !seen_audio {
                    session_ip = ip;
                }
            }
            "a" => {
                let dir = match v {
                    "sendrecv" => Some(Direction::SendRecv),
                    "sendonly" => Some(Direction::SendOnly),
                    "recvonly" => Some(Direction::RecvOnly),
                    "inactive" => Some(Direction::Inactive),
                    _ => None,
                };
                if let Some(d) = dir {
                    if in_audio {
                        media_dir = Some(d);
                    } else if !seen_audio {
                        session_dir = d;
                    }
                } else if in_audio {
                    if let Some(rest) = v.strip_prefix("rtpmap:") {
                        let mut it = rest.split_whitespace();
                        if let (Some(pt), Some(name)) = (it.next().and_then(|p| p.parse::<u8>().ok()), it.next()) {
                            maps.push((pt, name.to_ascii_lowercase()));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let ip = media_ip.or(session_ip)?;
    let port = port?;
    let mut direction = media_dir.unwrap_or(session_dir);
    // Old-style hold: c=0.0.0.0.
    if ip.is_unspecified() {
        direction = match direction {
            Direction::SendRecv | Direction::SendOnly => Direction::SendOnly,
            _ => Direction::Inactive,
        };
    }
    let name_of = |pt: u8| maps.iter().find(|(p, _)| *p == pt).map(|(_, n)| n.as_str());
    let mut codecs = Vec::new();
    let (mut dtmf8, mut dtmf48) = (None, None);
    for &pt in &fmts {
        match (pt, name_of(pt)) {
            (_, Some(n)) if n.starts_with("opus/48000") => codecs.push(Codec { pt, kind: Kind::Opus }),
            (_, Some(n)) if n.starts_with("pcmu/8000") => codecs.push(Codec { pt, kind: Kind::Pcmu }),
            (_, Some(n)) if n.starts_with("pcma/8000") => codecs.push(Codec { pt, kind: Kind::Pcma }),
            (_, Some(n)) if n.starts_with("telephone-event/8000") => dtmf8 = dtmf8.or(Some(pt)),
            (_, Some(n)) if n.starts_with("telephone-event/48000") => dtmf48 = dtmf48.or(Some(pt)),
            // Static numbers need no rtpmap line.
            (PT_PCMU, None) => codecs.push(Codec::PCMU),
            (PT_PCMA, None) => codecs.push(Codec::PCMA),
            _ => {}
        }
    }
    Some(Remote { addr: SocketAddr::new(ip, port), codecs, dtmf8, dtmf48, direction })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASTERISK_OFFER: &str = "v=0\r\no=- 1 2 IN IP4 10.0.0.5\r\ns=Asterisk\r\nc=IN IP4 10.0.0.5\r\nt=0 0\r\n\
        m=audio 14000 RTP/AVP 8 0 3 101\r\na=rtpmap:8 PCMA/8000\r\na=rtpmap:0 PCMU/8000\r\na=rtpmap:3 GSM/8000\r\n\
        a=rtpmap:101 telephone-event/8000\r\na=fmtp:101 0-16\r\na=ptime:20\r\na=sendrecv\r\n";

    #[test]
    fn reads_an_offer() {
        let r = parse(ASTERISK_OFFER).unwrap();
        assert_eq!(r.addr, "10.0.0.5:14000".parse().unwrap());
        assert_eq!(r.codecs, vec![Codec::PCMA, Codec::PCMU], "GSM is skipped, their order kept");
        assert_eq!(r.dtmf8, Some(101));
        assert_eq!(r.dtmf48, None);
        assert_eq!(r.direction, Direction::SendRecv);
    }

    #[test]
    fn reads_opus_with_their_number() {
        let offer = "v=0\r\no=- 1 1 IN IP4 10.0.0.7\r\ns=-\r\nc=IN IP4 10.0.0.7\r\nt=0 0\r\n\
            m=audio 16000 RTP/AVP 107 0 8 9 110\r\na=rtpmap:107 opus/48000/2\r\na=rtpmap:9 G722/8000\r\n\
            a=rtpmap:110 telephone-event/48000\r\na=sendrecv\r\n";
        let r = parse(offer).unwrap();
        assert_eq!(r.codecs, vec![Codec { pt: 107, kind: Kind::Opus }, Codec::PCMU, Codec::PCMA], "static 0 / 8 need no rtpmap");
        assert_eq!(r.dtmf48, Some(110));
        assert_eq!(r.pick(false), Some(Codec::PCMU), "Opus switched off: G.711");
        assert_eq!(r.dtmf_for(r.codec().unwrap()), Some(110));
        assert_eq!(r.keep_or_pick(Codec::OPUS), Codec { pt: 107, kind: Kind::Opus });
    }

    #[test]
    fn hold_forms() {
        let held = ASTERISK_OFFER.replace("a=sendrecv", "a=sendonly");
        assert_eq!(parse(&held).unwrap().direction, Direction::SendOnly);
        let old = ASTERISK_OFFER.replace("c=IN IP4 10.0.0.5", "c=IN IP4 0.0.0.0");
        assert_eq!(parse(&old).unwrap().direction, Direction::SendOnly);
        assert_eq!(Direction::SendOnly.answer_to(false), Direction::RecvOnly);
        assert_eq!(Direction::SendRecv.answer_to(true), Direction::SendOnly);
    }

    #[test]
    fn our_offer_reads_back() {
        let local = Local { ip: "192.168.1.20".parse().unwrap(), port: 40000, session_id: 7, version: 1 };
        let body = build(&local, &offer_codecs(true), &OFFER_DTMF, Direction::SendOnly);
        let r = parse(&body).unwrap();
        assert_eq!(r.addr, "192.168.1.20:40000".parse().unwrap());
        assert_eq!(r.codecs, vec![Codec::OPUS, Codec::PCMU, Codec::PCMA]);
        assert_eq!((r.dtmf8, r.dtmf48), (Some(PT_DTMF), Some(PT_DTMF48)));
        assert_eq!(r.direction, Direction::SendOnly);
    }
}
