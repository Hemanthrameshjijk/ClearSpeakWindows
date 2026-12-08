//! The few lines of SDP a voice call needs: our offer / answer, and reading the other side's.

use crate::g711::{PT_PCMA, PT_PCMU};
use std::net::{IpAddr, SocketAddr};

pub const PT_DTMF: u8 = 101;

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
            (Direction::SendOnly, _) => if local_hold { Direction::Inactive } else { Direction::RecvOnly },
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

/// Builds an SDP body. `codecs`: the audio payload types to list, preferred first.
pub fn build(local: &Local, codecs: &[u8], dtmf: Option<u8>, dir: Direction) -> String {
    let ipv = if local.ip.is_ipv6() { "IP6" } else { "IP4" };
    let mut fmts: Vec<String> = codecs.iter().map(|c| c.to_string()).collect();
    if let Some(d) = dtmf {
        fmts.push(d.to_string());
    }
    let mut s = format!(
        "v=0\r\no=ClearSpeak {} {} IN {ipv} {}\r\ns=ClearSpeak\r\nc=IN {ipv} {}\r\nt=0 0\r\nm=audio {} RTP/AVP {}\r\n",
        local.session_id,
        local.version,
        local.ip,
        local.ip,
        local.port,
        fmts.join(" ")
    );
    for &c in codecs {
        match c {
            PT_PCMU => s.push_str("a=rtpmap:0 PCMU/8000\r\n"),
            PT_PCMA => s.push_str("a=rtpmap:8 PCMA/8000\r\n"),
            _ => {}
        }
    }
    if let Some(d) = dtmf {
        s.push_str(&format!("a=rtpmap:{d} telephone-event/8000\r\na=fmtp:{d} 0-16\r\n"));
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
    /// The audio payload types offered, in the other side's order (only those we can do: PCMU / PCMA).
    pub codecs: Vec<u8>,
    pub dtmf: Option<u8>,
    pub direction: Direction,
}

impl Remote {
    /// The codec to use: the first one listed that we support.
    pub fn codec(&self) -> Option<u8> {
        self.codecs.first().copied()
    }
}

pub fn parse(body: &str) -> Option<Remote> {
    let mut session_ip: Option<IpAddr> = None;
    let mut media_ip: Option<IpAddr> = None;
    let mut port: Option<u16> = None;
    let mut fmts: Vec<u8> = Vec::new();
    let mut dtmf = None;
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
                            if name.to_ascii_lowercase().starts_with("telephone-event/8000") {
                                dtmf = Some(pt);
                            }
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
    let codecs: Vec<u8> = fmts.iter().copied().filter(|&f| f == PT_PCMU || f == PT_PCMA).collect();
    Some(Remote { addr: SocketAddr::new(ip, port), codecs, dtmf, direction })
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
        assert_eq!(r.codecs, vec![8, 0], "GSM is skipped, their order kept");
        assert_eq!(r.dtmf, Some(101));
        assert_eq!(r.direction, Direction::SendRecv);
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
        let body = build(&local, &[PT_PCMU, PT_PCMA], Some(PT_DTMF), Direction::SendOnly);
        let r = parse(&body).unwrap();
        assert_eq!(r.addr, "192.168.1.20:40000".parse().unwrap());
        assert_eq!(r.codecs, vec![0, 8]);
        assert_eq!(r.dtmf, Some(101));
        assert_eq!(r.direction, Direction::SendOnly);
    }
}
