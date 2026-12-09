//! Call audio: RTP in and out of each line, the 20 ms mixer (mic -> lines, lines -> speaker, conference mixing),
//! keypad tones (RFC 4733 telephone-event) and recording.
//!
//! The engine hands the processed (noise-cleaned, accent-converted) 48 kHz microphone to [`feed_mic`] from its audio
//! thread; the mixer plays the callers into the speaker ring the app gives it with [`Media::speaker`].

use crate::g711;
use crate::resample::{Down6, Up6};
use crate::LINES;
use dsp_core::{Consumer, Producer};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

/// 20 ms at 8 kHz.
pub const PTIME_SAMPLES: usize = 160;
const TICK: Duration = Duration::from_millis(20);
/// Start playing a caller once this much has arrived (60 ms), and drop back to it when more than `JITTER_MAX` waits.
const JITTER_TARGET: usize = 480;
const JITTER_MAX: usize = 1600;
/// A tone lasts 160 ms, then a 60 ms gap before the next one.
const DTMF_TICKS: u32 = 8;
const DTMF_GAP_TICKS: u32 = 3;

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
// Lines
// ---------------------------------------------------------------------------------------------------------------

struct Dtmf {
    event: u8,
    tick: u32,
    start_ts: u32,
}

pub struct LineMedia {
    gen: u64,
    socket: Arc<UdpSocket>,
    remote: SocketAddr,
    /// The first packet's source replaced `remote` (symmetric RTP: works behind NAT).
    learned: bool,
    pt: u8,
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
    jitter: VecDeque<i16>,
    primed: bool,
    dtmf_queue: VecDeque<u8>,
    dtmf: Option<Dtmf>,
    dtmf_gap: u32,
    recorder: Option<hound::WavWriter<std::io::BufWriter<std::fs::File>>>,
    pub record_path: Option<PathBuf>,
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub last_rx: Option<Instant>,
    recv_task: tokio::task::JoinHandle<()>,
}

impl Drop for LineMedia {
    fn drop(&mut self) {
        self.recv_task.abort();
        if let Some(w) = self.recorder.take() {
            let _ = w.finalize();
        }
    }
}

/// What the mixer reports about a line (for the snapshot and the tests).
#[derive(Debug, Clone, Copy, Default)]
pub struct LineStats {
    pub rx_packets: u64,
    pub tx_packets: u64,
}

pub struct Media {
    lines: [Option<LineMedia>; LINES],
    next_gen: u64,
    pub mic_gain: f32,
    pub speaker_gain: f32,
    pub muted: bool,
    speaker: Option<Producer<f32>>,
    mic: Consumer<f32>,
    down: Down6,
    up: Up6,
    mic8k: VecDeque<f32>,
    /// Test only: a fixed signal instead of the microphone (8 kHz samples, looped).
    pub test_signal: Option<Vec<f32>>,
    test_pos: usize,
    /// Test only: the last 8 kHz speaker output (before resampling).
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
            down: Down6::default(),
            up: Up6::default(),
            mic8k: VecDeque::new(),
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
        self.lines[i].as_ref().map(|l| LineStats { rx_packets: l.rx_packets, tx_packets: l.tx_packets }).unwrap_or_default()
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
        let w = hound::WavWriter::create(&path, spec).map_err(|e| e.to_string())?;
        l.recorder = Some(w);
        l.record_path = Some(path);
        Ok(())
    }

    /// Stops recording; returns the file.
    pub fn stop_recording(&mut self, i: usize) -> Option<PathBuf> {
        let l = self.lines[i].as_mut()?;
        if let Some(w) = l.recorder.take() {
            let _ = w.finalize();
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
}

/// Starts RTP for line `i` on an already-bound socket. Replaces whatever the line had.
pub fn start_line(media: &MediaRef, i: usize, socket: UdpSocket, remote: SocketAddr, pt: u8, dtmf_pt: Option<u8>) {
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
        pt,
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
        recv_task,
    });
}

/// The other side moved its media (re-INVITE) or changed codec.
pub fn update_remote(media: &MediaRef, i: usize, remote: SocketAddr, pt: u8, dtmf_pt: Option<u8>) {
    let mut m = media.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(l) = m.lines[i].as_mut() {
        if l.remote != remote {
            l.remote = remote;
            l.learned = false;
        }
        l.pt = pt;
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
    let mut pcm = Vec::with_capacity(PTIME_SAMPLES);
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
        if pt != g711::PT_PCMU && pt != g711::PT_PCMA {
            continue; // telephone-event, comfort noise...
        }
        if !l.play {
            continue;
        }
        pcm.clear();
        g711::decode(pt, payload, &mut pcm);
        l.jitter.extend(pcm.iter().copied());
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
    let mut scratch48 = vec![0.0f32; 4096];
    loop {
        tick.tick().await;
        let mut m = media.lock().unwrap_or_else(|e| e.into_inner());
        mix_once(&mut m, &mut scratch48);
    }
}

fn to_i16(x: f32) -> i16 {
    (x.clamp(-1.0, 1.0) * 32767.0) as i16
}

/// One 20 ms step. Public for the tests.
pub fn mix_once(m: &mut Media, scratch48: &mut Vec<f32>) {
    let live = m.live();
    MIC_WANTED.store(live, Ordering::Relaxed);

    // Microphone: drain the engine's 48 kHz frames into 8 kHz.
    let available = m.mic.slots();
    if available > 0 {
        scratch48.clear();
        if let Ok(chunk) = m.mic.read_chunk(available) {
            let (a, b) = chunk.as_slices();
            scratch48.extend_from_slice(a);
            scratch48.extend_from_slice(b);
            chunk.commit_all();
        }
        let mut out = Vec::with_capacity(scratch48.len() / 6 + 1);
        m.down.process(scratch48, &mut out);
        m.mic8k.extend(out);
    }
    // Keep at most 60 ms of microphone waiting (the engine and this timer drift apart slowly).
    while m.mic8k.len() > JITTER_TARGET {
        m.mic8k.pop_front();
    }
    if !live {
        m.mic8k.clear();
        for l in m.lines.iter_mut().flatten() {
            l.ts = l.ts.wrapping_add(PTIME_SAMPLES as u32);
        }
        return;
    }
    let mut mic = [0.0f32; PTIME_SAMPLES];
    if let Some(sig) = m.test_signal.as_ref().filter(|s| !s.is_empty()) {
        for v in mic.iter_mut() {
            *v = sig[m.test_pos % sig.len()];
            m.test_pos += 1;
        }
    } else if m.mic8k.len() >= PTIME_SAMPLES {
        for v in mic.iter_mut() {
            *v = m.mic8k.pop_front().unwrap_or(0.0);
        }
    }
    let gain = if m.muted { 0.0 } else { m.mic_gain };
    for v in mic.iter_mut() {
        *v *= gain;
    }

    // Each live line's caller, 20 ms.
    let mut remote = [[0.0f32; PTIME_SAMPLES]; LINES];
    for (i, slot) in m.lines.iter_mut().enumerate() {
        let Some(l) = slot.as_mut() else { continue };
        if !l.play {
            l.jitter.clear();
            l.primed = false;
            continue;
        }
        if !l.primed && l.jitter.len() >= JITTER_TARGET {
            l.primed = true;
        }
        if l.primed {
            if l.jitter.len() < PTIME_SAMPLES {
                l.primed = false; // ran dry: wait for a cushion again
            } else {
                for v in remote[i].iter_mut() {
                    *v = l.jitter.pop_front().unwrap_or(0) as f32 / 32768.0;
                }
            }
        }
    }

    // Send to each line: the mic, plus the other conference members.
    let conf: Vec<bool> = m.lines.iter().map(|l| l.as_ref().is_some_and(|l| l.conf && l.play)).collect();
    let mut speaker = [0.0f32; PTIME_SAMPLES];
    let mut packet = Vec::with_capacity(12 + PTIME_SAMPLES);
    let mut frame = [0i16; PTIME_SAMPLES];
    for i in 0..LINES {
        let Some(l) = m.lines[i].as_mut() else { continue };
        if l.play {
            for (s, r) in speaker.iter_mut().zip(remote[i].iter()) {
                *s += r;
            }
        }
        let mut out = mic;
        if conf[i] {
            for (j, r) in remote.iter().enumerate() {
                if j != i && conf[j] {
                    for (o, x) in out.iter_mut().zip(r.iter()) {
                        *o += x;
                    }
                }
            }
        }
        for (f, o) in frame.iter_mut().zip(out.iter()) {
            *f = to_i16(*o);
        }
        if let Some(w) = l.recorder.as_mut() {
            for (k, &f) in frame.iter().enumerate() {
                let _ = w.write_sample(f);
                let _ = w.write_sample(to_i16(remote[i][k]));
            }
        }
        packet.clear();
        if !l.send {
            l.ts = l.ts.wrapping_add(PTIME_SAMPLES as u32);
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
            let duration = (d.tick * PTIME_SAMPLES as u32).min(u16::MAX as u32) as u16;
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
            l.ts = l.ts.wrapping_add(PTIME_SAMPLES as u32);
            continue;
        }
        l.dtmf_gap = l.dtmf_gap.saturating_sub(1);
        rtp_header(&mut packet, l.marker, l.pt, l.seq, l.ts, l.ssrc);
        g711::encode(l.pt, &frame, &mut packet);
        let _ = l.socket.try_send_to(&packet, l.remote);
        l.marker = false;
        l.seq = l.seq.wrapping_add(1);
        l.ts = l.ts.wrapping_add(PTIME_SAMPLES as u32);
        l.tx_packets += 1;
    }

    // Callers to the speaker.
    let sg = m.speaker_gain;
    for v in speaker.iter_mut() {
        *v = (*v * sg).clamp(-1.0, 1.0);
    }
    m.last_speaker.clear();
    m.last_speaker.extend_from_slice(&speaker);
    let mut up = Vec::with_capacity(PTIME_SAMPLES * 6);
    m.up.process(&speaker, &mut up);
    if let Some(p) = m.speaker.as_mut() {
        for s in up {
            if p.push(s).is_err() {
                break;
            }
        }
    }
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
}
