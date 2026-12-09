//! Call audio: RTP in and out of each line, the 20 ms mixer (mic -> lines, lines -> speaker, conference mixing),
//! keypad tones (RFC 4733 telephone-event) and recording.
//!
//! Everything is mixed at 48 kHz, the engine's rate. Each line converts to its codec: Opus runs at 48 kHz as is;
//! G.711 lines go down to 8 kHz on the way out and back up on the way in (each line with its own filters).
//!
//! The engine hands the processed (noise-cleaned, accent-converted) 48 kHz microphone to [`feed_mic`] from its audio
//! thread; the mixer plays the callers into the speaker ring the app gives it with [`Media::set_speaker`].

use crate::g711;
use crate::resample::{Down6, Up6};
use crate::sdp::{Codec, Kind};
use crate::LINES;
use dsp_core::{Consumer, Producer};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

/// 20 ms at 48 kHz.
pub const FRAME: usize = 960;
/// 20 ms at 8 kHz.
pub const FRAME8: usize = 160;
const TICK: Duration = Duration::from_millis(20);
/// Start playing a caller once 60 ms has arrived, and drop back to that when more than 200 ms waits.
const JITTER_TARGET: usize = 3 * FRAME;
const JITTER_MAX: usize = 10 * FRAME;
/// A tone lasts 160 ms, then a 60 ms gap before the next one.
const DTMF_TICKS: u32 = 8;
const DTMF_GAP_TICKS: u32 = 3;
/// Opus voice bitrate (wideband speech is clear at 24-32 kbit/s).
const OPUS_BITRATE: i32 = 32_000;

// ---------------------------------------------------------------------------------------------------------------
// The microphone tap
// ---------------------------------------------------------------------------------------------------------------

static MIC: Mutex<Option<Producer<f32>>> = Mutex::new(None);
static MIC_WANTED: AtomicBool = AtomicBool::new(false);

/// The engine's final microphone frame (48 kHz mono, after noise removal and accent conversion). Called from the audio
/// thread for every frame: does nothing unless a call is live, and never blocks (`try_lock`, drops when full).
pub fn feed_mic(frame: &[f32]) {
    if !MIC_WANTED.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(mut guard) = MIC.try_lock() {
        if let Some(p) = guard.as_mut() {
            for &s in frame {
                if p.push(s).is_err() {
                    break;
                }
            }
        }
    }
}

/// A call is live and wants the microphone.
pub fn mic_wanted() -> bool {
    MIC_WANTED.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------------------------------------------
// Codecs per line
// ---------------------------------------------------------------------------------------------------------------

/// One line's encoder and decoder state.
enum Coder {
    G711 { down: Down6, up: Up6 },
    Opus { enc: Box<opus::Encoder>, dec: Box<opus::Decoder> },
}

impl Coder {
    fn new(codec: Codec) -> Coder {
        if codec.kind == Kind::Opus {
            let enc = opus::Encoder::new(48_000, opus::Channels::Mono, opus::Application::Voip);
            let dec = opus::Decoder::new(48_000, opus::Channels::Mono);
            if let (Ok(mut enc), Ok(dec)) = (enc, dec) {
                let _ = enc.set_bitrate(opus::Bitrate::Bits(OPUS_BITRATE));
                let _ = enc.set_inband_fec(true);
                let _ = enc.set_packet_loss_perc(5);
                return Coder::Opus { enc: Box::new(enc), dec: Box::new(dec) };
            }
        }
        Coder::G711 { down: Down6::default(), up: Up6::default() }
    }

    fn is_opus(&self) -> bool {
        matches!(self, Coder::Opus { .. })
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Lines
// ---------------------------------------------------------------------------------------------------------------

struct Dtmf {
    event: u8,
    tick: u32,
    start_ts: u32,
}

/// Recording of one line: 8 kHz stereo (left = agent, right = caller).
struct Recorder {
    wav: hound::WavWriter<std::io::BufWriter<std::fs::File>>,
    agent: Down6,
    caller: Down6,
}

pub struct LineMedia {
    gen: u64,
    socket: Arc<UdpSocket>,
    remote: SocketAddr,
    /// The first packet's source replaced `remote` (symmetric RTP: works behind NAT).
    learned: bool,
    codec: Codec,
    coder: Coder,
    dtmf_pt: Option<u8>,
    ssrc: u32,
    seq: u16,
    ts: u32,
    marker: bool,
    /// Audio goes out (not on hold either way).
    pub send: bool,
    /// The caller is heard (not on hold either way).
    pub play: bool,
    pub conf: bool,
    /// The caller at 48 kHz, waiting to be played.
    jitter: VecDeque<f32>,
    primed: bool,
    dtmf_queue: VecDeque<u8>,
    dtmf: Option<Dtmf>,
    dtmf_gap: u32,
    recorder: Option<Recorder>,
    pub record_path: Option<PathBuf>,
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub last_rx: Option<Instant>,
    /// How loud the caller was over the last 20 ms (0..1, for the window's waveform).
    pub level: f32,
    recv_task: tokio::task::JoinHandle<()>,
}

impl Drop for LineMedia {
    fn drop(&mut self) {
        self.recv_task.abort();
        if let Some(r) = self.recorder.take() {
            let _ = r.wav.finalize();
        }
    }
}

/// What the mixer reports about a line (for the snapshot and the tests).
#[derive(Debug, Clone, Copy, Default)]
pub struct LineStats {
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub level: f32,
}

pub struct Media {
    lines: [Option<LineMedia>; LINES],
    next_gen: u64,
    pub mic_gain: f32,
    pub speaker_gain: f32,
    pub muted: bool,
    speaker: Option<Producer<f32>>,
    mic: Consumer<f32>,
    mic48: VecDeque<f32>,
    /// How loud the agent was over the last 20 ms (0..1).
    pub mic_level: f32,
    /// Test only: a fixed 48 kHz signal instead of the microphone (looped).
    pub test_signal: Option<Vec<f32>>,
    test_pos: usize,
    /// Test only: the last 20 ms played to the speaker (48 kHz).
    pub last_speaker: Vec<f32>,
}

pub type MediaRef = Arc<Mutex<Media>>;

fn ssrc_seed(gen: u64) -> u32 {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    let mut x = t ^ gen.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x as u32
}

fn peak(s: &[f32]) -> f32 {
    s.iter().fold(0.0f32, |m, v| m.max(v.abs())).min(1.0)
}

impl Media {
    pub fn new() -> MediaRef {
        let (p, c) = dsp_core::make_ring_buffer(1.0);
        *MIC.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
        Arc::new(Mutex::new(Media {
            lines: Default::default(),
            next_gen: 1,
            mic_gain: 1.0,
            speaker_gain: 1.0,
            muted: false,
            speaker: None,
            mic: c,
            mic48: VecDeque::new(),
            mic_level: 0.0,
            test_signal: None,
            test_pos: 0,
            last_speaker: Vec::new(),
        }))
    }

    pub fn set_speaker(&mut self, p: Option<Producer<f32>>) {
        self.speaker = p;
    }

    pub fn has_speaker(&self) -> bool {
        self.speaker.is_some()
    }

    pub fn line(&mut self, i: usize) -> Option<&mut LineMedia> {
        self.lines.get_mut(i)?.as_mut()
    }

    pub fn stats(&self, i: usize) -> LineStats {
        self.lines[i]
            .as_ref()
            .map(|l| LineStats { rx_packets: l.rx_packets, tx_packets: l.tx_packets, level: l.level })
            .unwrap_or_default()
    }

    pub fn stop(&mut self, i: usize) {
        self.lines[i] = None;
    }

    /// Any line sends or plays audio now.
    pub fn live(&self) -> bool {
        self.lines.iter().flatten().any(|l| l.send || l.play)
    }

    pub fn start_recording(&mut self, i: usize, path: PathBuf) -> Result<(), String> {
        let Some(l) = self.lines[i].as_mut() else { return Err("no call on this line".into()) };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let spec = hound::WavSpec { channels: 2, sample_rate: 8000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        let wav = hound::WavWriter::create(&path, spec).map_err(|e| e.to_string())?;
        l.recorder = Some(Recorder { wav, agent: Down6::default(), caller: Down6::default() });
        l.record_path = Some(path);
        Ok(())
    }

    /// Stops recording; returns the file.
    pub fn stop_recording(&mut self, i: usize) -> Option<PathBuf> {
        let l = self.lines[i].as_mut()?;
        if let Some(r) = l.recorder.take() {
            let _ = r.wav.finalize();
        }
        l.record_path.take()
    }

    pub fn queue_dtmf(&mut self, i: usize, digit: char) -> bool {
        let Some(l) = self.lines[i].as_mut() else { return false };
        if l.dtmf_pt.is_none() {
            return false;
        }
        let event = match digit {
            '0'..='9' => digit as u8 - b'0',
            '*' => 10,
            '#' => 11,
            'A'..='D' => digit as u8 - b'A' + 12,
            // Hook flash (RFC 4733 event 16).
            '!' => 16,
            _ => return false,
        };
        l.dtmf_queue.push_back(event);
        true
    }

    pub fn supports_rfc4733(&self, i: usize) -> bool {
        self.lines[i].as_ref().is_some_and(|l| l.dtmf_pt.is_some())
    }

    /// The codec line `i` uses now.
    pub fn codec(&self, i: usize) -> Option<Codec> {
        self.lines[i].as_ref().map(|l| l.codec)
    }
}

/// Starts RTP for line `i` on an already-bound socket. Replaces whatever the line had.
pub fn start_line(media: &MediaRef, i: usize, socket: UdpSocket, remote: SocketAddr, codec: Codec, dtmf_pt: Option<u8>) {
    let socket = Arc::new(socket);
    let mut m = media.lock().unwrap_or_else(|e| e.into_inner());
    let gen = m.next_gen;
    m.next_gen += 1;
    let recv_task = tokio::spawn(recv_loop(media.clone(), i, gen, socket.clone()));
    m.lines[i] = Some(LineMedia {
        gen,
        socket,
        remote,
        learned: false,
        codec,
        coder: Coder::new(codec),
        dtmf_pt,
        ssrc: ssrc_seed(gen),
        seq: (ssrc_seed(gen ^ 0xABCD) & 0x7FFF) as u16,
        ts: ssrc_seed(gen ^ 0x1234),
        marker: true,
        send: true,
        play: true,
        conf: false,
        jitter: VecDeque::new(),
        primed: false,
        dtmf_queue: VecDeque::new(),
        dtmf: None,
        dtmf_gap: 0,
        recorder: None,
        record_path: None,
        rx_packets: 0,
        tx_packets: 0,
        last_rx: None,
        level: 0.0,
        recv_task,
    });
}

/// The other side moved its media (re-INVITE) or changed codec.
pub fn update_remote(media: &MediaRef, i: usize, remote: SocketAddr, codec: Codec, dtmf_pt: Option<u8>) {
    let mut m = media.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(l) = m.lines[i].as_mut() {
        if l.remote != remote {
            l.remote = remote;
            l.learned = false;
        }
        if l.codec.kind != codec.kind {
            l.coder = Coder::new(codec);
            l.jitter.clear();
            l.primed = false;
        }
        l.codec = codec;
        l.dtmf_pt = dtmf_pt;
    }
}

/// Parses an RTP packet: (payload type, payload). `None` for anything that is not RTP version 2.
pub fn parse_rtp(buf: &[u8]) -> Option<(u8, &[u8])> {
    if buf.len() < 12 || buf[0] >> 6 != 2 {
        return None;
    }
    let cc = (buf[0] & 0x0F) as usize;
    let mut start = 12 + 4 * cc;
    if buf[0] & 0x10 != 0 {
        if buf.len() < start + 4 {
            return None;
        }
        let words = u16::from_be_bytes([buf[start + 2], buf[start + 3]]) as usize;
        start += 4 + 4 * words;
    }
    let mut end = buf.len();
    if buf[0] & 0x20 != 0 {
        end = end.checked_sub(*buf.last()? as usize)?;
    }
    if start > end {
        return None;
    }
    Some((buf[1] & 0x7F, &buf[start..end]))
}

fn rtp_header(out: &mut Vec<u8>, marker: bool, pt: u8, seq: u16, ts: u32, ssrc: u32) {
    out.push(0x80);
    out.push(if marker { 0x80 } else { 0 } | (pt & 0x7F));
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&ts.to_be_bytes());
    out.extend_from_slice(&ssrc.to_be_bytes());
}

async fn recv_loop(media: MediaRef, i: usize, gen: u64, socket: Arc<UdpSocket>) {
    let mut buf = vec![0u8; 2048];
    let mut pcm16 = Vec::with_capacity(FRAME8);
    let mut pcm8 = Vec::with_capacity(FRAME8);
    let mut pcm48 = vec![0.0f32; 5760];
    loop {
        let Ok((n, from)) = socket.recv_from(&mut buf).await else {
            tokio::time::sleep(Duration::from_millis(5)).await;
            continue;
        };
        let Some((pt, payload)) = parse_rtp(&buf[..n]) else { continue };
        let mut m = media.lock().unwrap_or_else(|e| e.into_inner());
        let Some(l) = m.lines[i].as_mut().filter(|l| l.gen == gen) else { return };
        if !l.learned {
            l.remote = from;
            l.learned = true;
        }
        l.rx_packets += 1;
        l.last_rx = Some(Instant::now());
        // Only the call's audio codec: telephone-event, comfort noise and anything else are skipped.
        if pt != l.codec.pt || !l.play {
            continue;
        }
        match &mut l.coder {
            Coder::G711 { up, .. } => {
                pcm16.clear();
                g711::decode(pt, payload, &mut pcm16);
                pcm8.clear();
                pcm8.extend(pcm16.iter().map(|&s| s as f32 / 32768.0));
                let mut out = Vec::with_capacity(pcm8.len() * 6);
                up.process(&pcm8, &mut out);
                l.jitter.extend(out);
            }
            Coder::Opus { dec, .. } => {
                if let Ok(n) = dec.decode_float(payload, &mut pcm48, false) {
                    l.jitter.extend(pcm48[..n].iter().copied());
                }
            }
        }
        if l.jitter.len() > JITTER_MAX {
            let drop = l.jitter.len() - JITTER_TARGET;
            l.jitter.drain(..drop);
        }
    }
}

/// Runs the 20 ms mixer until the runtime stops.
pub async fn mixer_loop(media: MediaRef) {
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut scratch = Vec::with_capacity(8192);
    loop {
        tick.tick().await;
        let mut m = media.lock().unwrap_or_else(|e| e.into_inner());
        mix_once(&mut m, &mut scratch);
    }
}

fn to_i16(x: f32) -> i16 {
    (x.clamp(-1.0, 1.0) * 32767.0) as i16
}

/// One 20 ms step. Public for the tests.
pub fn mix_once(m: &mut Media, scratch: &mut Vec<f32>) {
    let live = m.live();
    MIC_WANTED.store(live, Ordering::Relaxed);

    // Microphone: the engine's 48 kHz frames.
    let available = m.mic.slots();
    if available > 0 {
        scratch.clear();
        if let Ok(chunk) = m.mic.read_chunk(available) {
            let (a, b) = chunk.as_slices();
            scratch.extend_from_slice(a);
            scratch.extend_from_slice(b);
            chunk.commit_all();
        }
        m.mic48.extend(scratch.iter().copied());
    }
    // Keep at most 60 ms of microphone waiting (the engine and this timer drift apart slowly).
    while m.mic48.len() > JITTER_TARGET {
        m.mic48.pop_front();
    }
    if !live {
        m.mic48.clear();
        m.mic_level = 0.0;
        for l in m.lines.iter_mut().flatten() {
            l.ts = l.ts.wrapping_add(l.codec.frame_ts());
            l.level = 0.0;
        }
        return;
    }
    let mut mic = vec![0.0f32; FRAME];
    if let Some(sig) = m.test_signal.as_ref().filter(|s| !s.is_empty()) {
        for v in mic.iter_mut() {
            *v = sig[m.test_pos % sig.len()];
            m.test_pos += 1;
        }
    } else if m.mic48.len() >= FRAME {
        for v in mic.iter_mut() {
            *v = m.mic48.pop_front().unwrap_or(0.0);
        }
    }
    let gain = if m.muted { 0.0 } else { m.mic_gain };
    for v in mic.iter_mut() {
        *v *= gain;
    }
    m.mic_level = peak(&mic);

    // Each live line's caller, 20 ms.
    let mut remote = vec![vec![0.0f32; FRAME]; LINES];
    for (i, slot) in m.lines.iter_mut().enumerate() {
        let Some(l) = slot.as_mut() else { continue };
        if !l.play {
            l.jitter.clear();
            l.primed = false;
            l.level = 0.0;
            continue;
        }
        if !l.primed && l.jitter.len() >= JITTER_TARGET {
            l.primed = true;
        }
        if l.primed {
            if l.jitter.len() < FRAME {
                l.primed = false; // ran dry: wait for a cushion again
            } else {
                for v in remote[i].iter_mut() {
                    *v = l.jitter.pop_front().unwrap_or(0.0);
                }
            }
        }
        l.level = peak(&remote[i]);
    }

    // Send to each line: the mic, plus the other conference members.
    let conf: Vec<bool> = m.lines.iter().map(|l| l.as_ref().is_some_and(|l| l.conf && l.play)).collect();
    let mut speaker = vec![0.0f32; FRAME];
    let mut packet = Vec::with_capacity(12 + 1500);
    let mut out8 = Vec::with_capacity(FRAME8);
    let mut frame8 = [0i16; FRAME8];
    let mut opus_buf = [0u8; 1275];
    for i in 0..LINES {
        let Some(l) = m.lines[i].as_mut() else { continue };
        if l.play {
            for (s, r) in speaker.iter_mut().zip(remote[i].iter()) {
                *s += r;
            }
        }
        let mut out = mic.clone();
        if conf[i] {
            for (j, r) in remote.iter().enumerate() {
                if j != i && conf[j] {
                    for (o, x) in out.iter_mut().zip(r.iter()) {
                        *o += x;
                    }
                }
            }
        }
        for v in out.iter_mut() {
            *v = v.clamp(-1.0, 1.0);
        }
        if let Some(r) = l.recorder.as_mut() {
            let (mut a8, mut c8) = (Vec::with_capacity(FRAME8), Vec::with_capacity(FRAME8));
            r.agent.process(&out, &mut a8);
            r.caller.process(&remote[i], &mut c8);
            for (a, c) in a8.iter().zip(c8.iter()) {
                let _ = r.wav.write_sample(to_i16(*a));
                let _ = r.wav.write_sample(to_i16(*c));
            }
        }
        let step = l.codec.frame_ts();
        // G.711 needs 8 kHz even while not sending, so its filter keeps running smoothly.
        let encoded8 = if let Coder::G711 { down, .. } = &mut l.coder {
            out8.clear();
            down.process(&out, &mut out8);
            for (f, o) in frame8.iter_mut().zip(out8.iter()) {
                *f = to_i16(*o);
            }
            true
        } else {
            false
        };
        if !l.send {
            l.ts = l.ts.wrapping_add(step);
            l.marker = true;
            continue;
        }
        // Keypad tone in progress, or the next one waiting.
        if l.dtmf.is_none() && l.dtmf_gap == 0 {
            if let Some(event) = l.dtmf_queue.pop_front() {
                l.dtmf = Some(Dtmf { event, tick: 0, start_ts: l.ts });
            }
        }
        if let (Some(d), Some(dpt)) = (l.dtmf.as_mut(), l.dtmf_pt) {
            d.tick += 1;
            let end = d.tick >= DTMF_TICKS;
            let duration = (d.tick * step).min(u16::MAX as u32) as u16;
            let sends = if end { 3 } else { 1 };
            for _ in 0..sends {
                packet.clear();
                rtp_header(&mut packet, d.tick == 1, dpt, l.seq, d.start_ts, l.ssrc);
                packet.push(d.event);
                packet.push(if end { 0x80 } else { 0 } | 10);
                packet.extend_from_slice(&duration.to_be_bytes());
                let _ = l.socket.try_send_to(&packet, l.remote);
                l.seq = l.seq.wrapping_add(1);
                l.tx_packets += 1;
            }
            if end {
                l.dtmf = None;
                l.dtmf_gap = DTMF_GAP_TICKS;
            }
            l.ts = l.ts.wrapping_add(step);
            continue;
        }
        l.dtmf_gap = l.dtmf_gap.saturating_sub(1);
        packet.clear();
        rtp_header(&mut packet, l.marker, l.codec.pt, l.seq, l.ts, l.ssrc);
        match &mut l.coder {
            Coder::G711 { .. } if encoded8 => g711::encode(l.codec.pt, &frame8, &mut packet),
            Coder::Opus { enc, .. } => match enc.encode_float(&out, &mut opus_buf) {
                Ok(n) => packet.extend_from_slice(&opus_buf[..n]),
                Err(_) => continue,
            },
            _ => continue,
        }
        let _ = l.socket.try_send_to(&packet, l.remote);
        l.marker = false;
        l.seq = l.seq.wrapping_add(1);
        l.ts = l.ts.wrapping_add(step);
        l.tx_packets += 1;
    }

    // Callers to the speaker.
    let sg = m.speaker_gain;
    for v in speaker.iter_mut() {
        *v = (*v * sg).clamp(-1.0, 1.0);
    }
    m.last_speaker.clear();
    m.last_speaker.extend_from_slice(&speaker);
    if let Some(p) = m.speaker.as_mut() {
        for &s in &speaker {
            if p.push(s).is_err() {
                break;
            }
        }
    }
}

/// Line `i` uses Opus (for the tests).
pub fn is_opus(m: &Media, i: usize) -> bool {
    m.lines[i].as_ref().is_some_and(|l| l.coder.is_opus())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtp_header_round_trips() {
        let mut p = Vec::new();
        rtp_header(&mut p, true, 8, 7, 160, 42);
        p.extend_from_slice(&[1, 2, 3]);
        let (pt, payload) = parse_rtp(&p).unwrap();
        assert_eq!(pt, 8);
        assert_eq!(payload, &[1, 2, 3]);
        assert!(parse_rtp(&[0u8; 5]).is_none());
    }

    #[test]
    fn opus_round_trips_a_tone() {
        let mut c = Coder::new(Codec::OPUS);
        let Coder::Opus { enc, dec } = &mut c else { panic!("Opus coder") };
        let tone: Vec<f32> = (0..FRAME * 10).map(|i| 0.3 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin()).collect();
        let mut out = vec![0.0f32; 5760];
        let mut buf = [0u8; 1275];
        let mut last = 0.0;
        for chunk in tone.chunks(FRAME) {
            let n = enc.encode_float(chunk, &mut buf).expect("encodes");
            let got = dec.decode_float(&buf[..n], &mut out, false).expect("decodes");
            assert_eq!(got, FRAME);
            last = (out[..got].iter().map(|v| v * v).sum::<f32>() / got as f32).sqrt();
        }
        assert!(last > 0.15, "the tone comes back (rms {last})");
    }
}
