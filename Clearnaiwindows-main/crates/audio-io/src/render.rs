//! Real-time hardware render via WASAPI shared-mode, event-driven playback,
//! pulling fixed `dsp_core::FRAME_SAMPLES` frames from a
//! `dsp_core::Consumer<f32>` and writing them to the device.
//!
//! Same real-time-priority gap as `capture.rs`: the `wasapi` crate exposes
//! no MMCSS/thread-priority helper, so this thread runs at normal OS
//! scheduling priority. Not faked here.

#![cfg(windows)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use dsp_core::{Consumer, FrameCounters, FRAME_SAMPLES};
use wasapi::{initialize_mta, Device, DeviceEnumerator, Direction, StreamMode};

use crate::follow::{self, Target as RenderTarget};

use crate::bytes::push_f32_le;
use crate::devices::{find_render_device_by_name, open_render_device_by_id};
use crate::{engine_wave_format, warn_if_buffer_size_mismatched, RECONNECT_BACKOFF, REQUESTED_BUFFER_DURATION_HNS};

// NOTE: same as capture.rs - `wasapi::Device` is not `Send` (raw COM
// pointer), so only the device id `String` crosses into the render thread;
// the `Device`/`IAudioClient` are (re)activated from inside that thread.

/// Owns the hardware-render OS thread. Dropping (or calling `stop`) signals
/// the thread to stop and joins it.
pub struct HardwareRender {
    stop_flag: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl HardwareRender {
    /// Opens the system default render device and starts pulling frames
    /// from `consumer` to play out. `counters` receives live underrun
    /// telemetry (see `render_loop`). The default is looked up again on every
    /// reconnect, so if the device it first resolved to goes away (Krisp
    /// closed, headset unplugged) playback moves to whatever Windows now
    /// considers the default instead of retrying the dead one forever.
    pub fn start_default(consumer: Consumer<f32>, counters: Arc<FrameCounters>) -> Result<Self> {
        // Checked once here so "there is no default render device at all" is
        // still reported to the caller as an error.
        default_render_device()?;
        Self::spawn(RenderTarget::Default, consumer, counters, false)
    }

    /// Opens the render device whose friendly name contains `name_substr`
    /// (case-insensitive) - e.g. "CABLE Input" to render into VB-Cable
    /// instead of the user's real speakers.
    pub fn start_by_name(name_substr: &str, consumer: Consumer<f32>, counters: Arc<FrameCounters>) -> Result<Self> {
        let device = find_render_device_by_name(name_substr)?
            .with_context(|| format!("no render device matching '{name_substr}'"))?;
        let device_id = device.get_id().context("reading render device id")?;
        Self::start_on_device_id(&device_id, consumer, counters)
    }

    /// Opens a specific render device by its enumerated device id (see
    /// `devices::list_render_devices` / `devices::find_vb_cable_endpoints`).
    /// This is the entry point the virtual-mic pipeline uses to render
    /// specifically into "CABLE Input" rather than whatever the OS default
    /// happens to be.
    pub fn start_on_device_id(device_id: &str, consumer: Consumer<f32>, counters: Arc<FrameCounters>) -> Result<Self> {
        Self::spawn(RenderTarget::Id(device_id.to_string()), consumer, counters, false)
    }

    /// Like `start_on_device_id`, but while that device is not connected it plays on the Windows default output
    /// instead (or the first real output when the default is a virtual device), and goes back to the chosen device
    /// when it returns. For listening paths like the Monitor, where some sound beats silence. Never for the
    /// virtual-mic target.
    pub fn start_on_device_id_or_default(device_id: &str, consumer: Consumer<f32>, counters: Arc<FrameCounters>) -> Result<Self> {
        Self::spawn(RenderTarget::Id(device_id.to_string()), consumer, counters, true)
    }

    fn spawn(target: RenderTarget, consumer: Consumer<f32>, counters: Arc<FrameCounters>, allow_fallback: bool) -> Result<Self> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let thread_stop = stop_flag.clone();

        let handle = thread::Builder::new()
            .name("audio-io-hw-render".into())
            .spawn(move || {
                let mut consumer = consumer;
                // Best-effort: see `mmcss.rs` - failure is silent and
                // harmless (thread just stays at normal priority). Held for
                // the whole thread's lifetime, across reconnects, not
                // re-acquired per `render_loop` call below.
                let _mmcss_guard = crate::mmcss::elevate_current_thread();
                // Real hardware finding: a WASAPI failure here (device
                // disabled/removed, sleep/wake, another app grabbing
                // exclusive mode) is very often transient, but this loop
                // used to just exit on the first `render_loop` error -
                // permanently killing playback until the whole app was
                // restarted, while the pipeline thread on the other end of
                // `consumer` kept running and spun forever logging "output
                // ring buffer full" once nothing was left to drain it. Retry
                // with a backoff instead, so the device is transparently
                // reopened once it comes back (or once shared/exclusive
                // contention clears), matching the "always warm, self
                // healing" behavior the rest of this crate already has for
                // toggles.
                let mut failed_attempts: u32 = 0;
                while !thread_stop.load(Ordering::Relaxed) {
                    let mut streaming = false;
                    let result = render_loop(&target, &mut consumer, &thread_stop, &counters, failed_attempts, &mut streaming, allow_fallback);
                    if streaming {
                        failed_attempts = 0;
                    }
                    if let Ok(true) = result {
                        // A better device appeared (default changed, the device came back under a new id).
                        continue;
                    }
                    if let Err(e) = result {
                        failed_attempts += 1;
                        // A device that stays unavailable (unplugged headset,
                        // stale id) fails identically on every attempt: say so
                        // on the first failure and then about once a minute,
                        // not every backoff for hours.
                        if failed_attempts == 1 || failed_attempts % 12 == 0 {
                            crate::report_error(&format!(
                                "[audio-io] hardware render thread error (attempt {failed_attempts}), retrying every {}s: {e:#}",
                                RECONNECT_BACKOFF.as_secs()
                            ));
                        }
                    }
                    if thread_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    // Quick retries first, then every 5 s for a device that is simply gone (unplugged headset).
                    let backoff = if failed_attempts <= 3 { RECONNECT_BACKOFF } else { RECONNECT_BACKOFF * 5 / 2 };
                    wait_discarding(backoff, &mut consumer, &thread_stop);
                }
            })
            .context("spawning hardware render thread")?;

        Ok(Self {
            stop_flag,
            handle: Some(handle),
        })
    }

    /// Signals the render thread to stop and blocks until it exits.
    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for HardwareRender {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn default_render_device() -> Result<Device> {
    DeviceEnumerator::new()
        .context("creating WASAPI device enumerator")?
        .get_default_device(&Direction::Render)
        .context("opening default render device")
}

/// Sleeps for `duration` (like `sleep_respecting_stop`) while emptying
/// `consumer` every few milliseconds. Used while the device is unavailable:
/// nothing is playing the audio, so (a) the producer side must never find the
/// ring full - it would drop and log "output ring buffer full" on every frame
/// for as long as the device stays away - and (b) what piled up during the
/// outage must not be played late once the device returns. A ring that filled
/// during an outage stays full afterwards (producer and consumer both run at
/// real time), i.e. up to the ring's 2 s of extra latency until the app is
/// restarted.
fn wait_discarding(duration: Duration, consumer: &mut Consumer<f32>, stop_flag: &Arc<AtomicBool>) {
    let slice = Duration::from_millis(10);
    let mut remaining = duration;
    while remaining > Duration::ZERO {
        if stop_flag.load(Ordering::Relaxed) {
            return;
        }
        while consumer.pop().is_ok() {}
        let step = remaining.min(slice);
        thread::sleep(step);
        remaining -= step;
    }
}

fn render_loop(
    target: &RenderTarget,
    consumer: &mut Consumer<f32>,
    stop_flag: &Arc<AtomicBool>,
    counters: &FrameCounters,
    failed_attempts: u32,
    streaming: &mut bool,
    allow_fallback: bool,
) -> Result<bool> {
    let _ = initialize_mta();

    // No fallback to the default unless the caller asked for it (`start_on_device_id_or_default`): for the
    // virtual-mic cable that would play the cleaned voice out of the real speakers. A device that is not connected is
    // reported as such instead of activating a dead id (which failed with 0x88890004 on every retry); one that came
    // back under a new id is found by name.
    let choice = follow::resolve(&Direction::Render, target, allow_fallback).with_context(|| match target {
        RenderTarget::Id(id) => format!("render device '{id}' is not connected"),
        RenderTarget::Default => "there is no default render device".to_string(),
    })?;
    let device = open_render_device_by_id(&choice.id)
        .with_context(|| format!("re-opening render device '{}' on render thread", choice.id))?;
    let name = device.get_friendlyname().unwrap_or_else(|_| "unnamed device".to_string());
    let mut audio_client = device
        .get_iaudioclient()
        .with_context(|| format!("activating IAudioClient on render device '{name}'"))?;

    let format = engine_wave_format();

    // Explicitly request a 10ms (480-sample) buffer rather than trusting
    // whatever `get_device_period()`'s default/min period happens to be -
    // see `REQUESTED_BUFFER_DURATION_HNS` docs in `lib.rs` for why (the
    // reference PipeWire port silently got a 256ms buffer until it did the
    // analogous thing explicitly).
    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: REQUESTED_BUFFER_DURATION_HNS,
    };

    audio_client
        .initialize_client(&format, &Direction::Render, &mode)
        .context("initializing render AudioClient (shared, event-driven)")?;

    // Speculative defense, unverified without real hardware: confirm WASAPI
    // actually honored the request above before we start streaming.
    warn_if_buffer_size_mismatched(&audio_client, "hardware render");

    let event_handle = audio_client
        .set_get_eventhandle()
        .context("getting render event handle")?;
    let render_client = audio_client
        .get_audiorenderclient()
        .context("getting IAudioRenderClient")?;

    // Pre-fill one buffer's worth of silence before starting the stream, as
    // WASAPI shared-mode render expects the buffer primed before the clock
    // starts ticking.
    let buffer_frames = audio_client
        .get_buffer_size()
        .context("querying render buffer size")?;
    {
        let mut silence: VecDeque<u8> = VecDeque::with_capacity(buffer_frames as usize * 4);
        for _ in 0..buffer_frames {
            push_f32_le(&mut silence, 0.0);
        }
        render_client
            .write_to_device_from_deque(buffer_frames as usize, &mut silence, None)
            .context("priming render buffer with silence")?;
    }

    audio_client
        .start_stream()
        .context("starting render stream")?;
    *streaming = true;
    crate::report_error(&if failed_attempts > 0 {
        format!("[audio-io] INFO: hardware render is playing on '{name}' after {failed_attempts} failed attempt(s)")
    } else {
        format!(
            "[audio-io] INFO: hardware render started on '{name}'{}",
            if choice.fallback { " (the chosen output is not connected; using this one until it is back)" } else { "" }
        )
    });

    let mut pending: Vec<f32> = Vec::with_capacity(FRAME_SAMPLES);
    let mut out_bytes: VecDeque<u8> = VecDeque::with_capacity(FRAME_SAMPLES * 4 * 4);

    // Only a gap in the middle of playing audio is an underrun (a heard glitch). Idle time - nothing feeding this
    // device, between calls - is plain silence and is not counted. Logged at most every 30 s.
    let mut last_underrun_log: Option<std::time::Instant> = None;
    let mut underruns_since_log: u64 = 0;
    // Plays only with a cushion queued, so a bursty source (a softphone through the driver) does not glitch.
    let mut refill = Refill::default();
    // Output delay control: see `LatencyTrim`.
    let mut trim = LatencyTrim::default();
    let mut trims_since_log = 0u32;
    let mut last_trim_log: Option<std::time::Instant> = None;
    let watch = follow::SwitchWatch::start(Direction::Render, target.clone(), choice.clone(), allow_fallback);
    let mut last_headset_check = std::time::Instant::now();
    // Playing into the same Bluetooth headset that is the microphone in call mode (the Monitor on the earbuds) can
    // make the headset glitch. The user wants to hear themselves, so it keeps playing; the log only notes it, which
    // explains glitches heard there. Only possible for a render sharing the mic's counters (Monitor, virtual-mic
    // target); a cable or the ClearSpeak device never matches a headset's name.
    let mut same_headset = false;
    while !stop_flag.load(Ordering::Relaxed) {
        if event_handle.wait_for_event(1000).is_err() {
            bail!("render event wait failed or timed out; render device likely became unavailable");
        }
        if watch.due() {
            audio_client.stop_stream().ok();
            return Ok(true);
        }
        if last_headset_check.elapsed() >= Duration::from_secs(1) {
            last_headset_check = std::time::Instant::now();
            let now_same = counters.hands_free.load(Ordering::Relaxed)
                && counters.capture_device.lock().map_or(false, |mic| follow::same_physical_device(&name, &mic));
            if now_same != same_headset {
                same_headset = now_same;
                crate::report_error(&if now_same {
                    format!("[audio-io] INFO: '{name}' is the same Bluetooth headset as the microphone (call mode); it plays, but the headset may glitch")
                } else {
                    format!("[audio-io] INFO: '{name}' is no longer the microphone's headset")
                });
            }
        }

        let available = audio_client
            .get_available_space_in_frames()
            .context("querying available render buffer space")?;
        if available == 0 {
            continue;
        }

        // Pull whole FRAME_SAMPLES-sized chunks from the ring buffer until
        // we have enough samples to fill the available device buffer space,
        // padding the tail with silence on underrun so WASAPI never sees a
        // short write.
        // The ring only grows when the producer was late (the late audio still plays after the silence that covered
        // it), so without this every hiccup added delay for the rest of the call.
        let dropped = trim.check(consumer.slots(), std::time::Instant::now());
        if dropped > 0 {
            for _ in 0..dropped {
                let _ = consumer.pop();
            }
            trims_since_log += 1;
            if last_trim_log.map_or(true, |t: std::time::Instant| t.elapsed() >= std::time::Duration::from_secs(60)) {
                crate::report_error(&format!(
                    "[audio-io] INFO: '{name}' output delay trimmed back to {} ms ({trims_since_log} trim(s) since the last note)",
                    TRIM_TO_SAMPLES / 48
                ));
                last_trim_log = Some(std::time::Instant::now());
                trims_since_log = 0;
            }
        }

        while pending.len() < available as usize {
            let start = pending.len();
            pending.resize(start + FRAME_SAMPLES, 0.0);
            let now = std::time::Instant::now();
            if !refill.ready(consumer.slots(), now) {
                // Idle or refilling the cushion: this frame stays silent, and that is not a glitch.
                continue;
            }
            let got = pull_frame(consumer, &mut pending[start..]);
            if got == FRAME_SAMPLES && (std::mem::take(&mut trim.fade_in) | std::mem::take(&mut refill.fade_in)) {
                for (i, v) in pending[start..start + TRIM_FADE].iter_mut().enumerate() {
                    *v *= i as f32 / TRIM_FADE as f32;
                }
            }
            if got < FRAME_SAMPLES {
                refill.ran_dry(now);
                counters.output_underruns.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                underruns_since_log += 1;
                let due = last_underrun_log.map_or(true, |t| t.elapsed() >= std::time::Duration::from_secs(30));
                if due {
                    crate::report_error(&format!(
                        "[audio-io] render underrun on '{name}': {underruns_since_log} frame(s) padded with silence since the last note"
                    ));
                    last_underrun_log = Some(std::time::Instant::now());
                    underruns_since_log = 0;
                }
            }
        }

        out_bytes.clear();
        for &sample in pending.iter().take(available as usize) {
            push_f32_le(&mut out_bytes, sample);
        }
        render_client
            .write_to_device_from_deque(available as usize, &mut out_bytes, None)
            .context("writing render audio to device")?;

        pending.drain(0..available as usize);

        if stop_flag.load(Ordering::Relaxed) {
            break;
        }
    }

    audio_client.stop_stream().ok();
    Ok(false)
}

/// Pulls up to `out.len()` samples from `consumer` into `out`, returning how
/// many real samples were copied. Any remaining tail of `out` is left as
/// whatever it already was (callers pre-zero it), i.e. silence on underrun.
/// Above this many queued samples (80 ms) for `TRIM_AFTER`, the output delay is trimmed back to `TRIM_TO_SAMPLES`.
const TRIM_ABOVE_SAMPLES: usize = FRAME_SAMPLES * 8;
const TRIM_TO_SAMPLES: usize = FRAME_SAMPLES * 3;
const TRIM_AFTER: std::time::Duration = std::time::Duration::from_millis(500);
/// Fade-in (2 ms) on the first frame after a trim, so the cut does not click.
const TRIM_FADE: usize = 96;

/// Keeps the output delay bounded. Normal level swings (bursty device wake-ups) stay well under 80 ms; only a level
/// that stays above it for half a second is trimmed, in whole frames, back to 30 ms.
#[derive(Default)]
struct LatencyTrim {
    over_since: Option<std::time::Instant>,
    /// Fade the next full frame in (set after a trim).
    fade_in: bool,
}

impl LatencyTrim {
    /// How many samples to drop now (a whole number of frames), given the queued level.
    fn check(&mut self, level: usize, now: std::time::Instant) -> usize {
        if level <= TRIM_ABOVE_SAMPLES {
            self.over_since = None;
            return 0;
        }
        let since = *self.over_since.get_or_insert(now);
        if now.duration_since(since) < TRIM_AFTER {
            return 0;
        }
        self.over_since = None;
        self.fade_in = true;
        (level - TRIM_TO_SAMPLES) / FRAME_SAMPLES * FRAME_SAMPLES
    }
}

/// Cushion queued before playing starts again after the output ran dry (and at the very start): 20 ms.
const REFILL_MIN: usize = FRAME_SAMPLES * 2;
/// Largest cushion (60 ms): stays under `TRIM_ABOVE_SAMPLES`, so the delay control never fights it.
const REFILL_MAX: usize = FRAME_SAMPLES * 6;
/// A gap within this long of the previous one means the source is bursty: the cushion grows by one frame.
const REFILL_GROW_WITHIN: std::time::Duration = std::time::Duration::from_secs(10);
/// This long without a gap gives one frame of cushion back (less delay once the source is steady).
const REFILL_SHRINK_AFTER: std::time::Duration = std::time::Duration::from_secs(60);

/// Plays only from a cushion. Without it, a source that delivers in bursts (a softphone through the ClearSpeak driver
/// hands over 20-40 ms at a time) left the device a frame short between bursts: 10 ms holes in the middle of words.
/// After running dry the output stays silent until the cushion is queued again, then fades in. Repeated gaps grow the
/// cushion (up to 60 ms); a steady minute shrinks it again. Waiting for the cushion is silence, not an underrun.
struct Refill {
    playing: bool,
    target: usize,
    last_dry: Option<std::time::Instant>,
    steady_since: Option<std::time::Instant>,
    /// Fade the next full frame in (set when playing starts again).
    fade_in: bool,
}

impl Default for Refill {
    fn default() -> Self {
        Self { playing: false, target: REFILL_MIN, last_dry: None, steady_since: None, fade_in: false }
    }
}

impl Refill {
    /// May a frame be taken now, with `queued` samples waiting?
    fn ready(&mut self, queued: usize, now: std::time::Instant) -> bool {
        if !self.playing {
            if queued < self.target {
                return false;
            }
            self.playing = true;
            self.fade_in = true;
            self.steady_since = Some(now);
        }
        if self.target > REFILL_MIN && self.steady_since.is_some_and(|t| now.duration_since(t) >= REFILL_SHRINK_AFTER) {
            self.target -= FRAME_SAMPLES;
            self.steady_since = Some(now);
        }
        true
    }

    /// The output ran dry while playing (a heard gap): refill before playing again, with more cushion if gaps repeat.
    fn ran_dry(&mut self, now: std::time::Instant) {
        if self.last_dry.is_some_and(|t| now.duration_since(t) < REFILL_GROW_WITHIN) {
            self.target = (self.target + FRAME_SAMPLES).min(REFILL_MAX);
        }
        self.last_dry = Some(now);
        self.playing = false;
        self.steady_since = None;
    }
}

/// Takes one whole frame, or nothing: a frame still being written by the pipeline thread is left for the next
/// wake-up instead of playing its first half, a hole of silence, and the second half later.
fn pull_frame(consumer: &mut Consumer<f32>, out: &mut [f32]) -> usize {
    if consumer.slots() < out.len() {
        return 0;
    }
    let mut n = 0;
    for slot in out.iter_mut() {
        match consumer.pop() {
            Ok(sample) => {
                *slot = sample;
                n += 1;
            }
            Err(_) => break,
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use dsp_core::RingBuffer;

    #[test]
    fn a_half_written_frame_is_not_split() {
        let (mut producer, mut consumer) = RingBuffer::<f32>::new(FRAME_SAMPLES * 4);
        for _ in 0..FRAME_SAMPLES / 2 {
            producer.push(0.5).unwrap();
        }
        let mut out = vec![0.0f32; FRAME_SAMPLES];
        assert_eq!(pull_frame(&mut consumer, &mut out), 0, "half a frame stays queued");
        for _ in 0..FRAME_SAMPLES / 2 {
            producer.push(0.5).unwrap();
        }
        assert_eq!(pull_frame(&mut consumer, &mut out), FRAME_SAMPLES);
        assert!(out.iter().all(|&v| v == 0.5), "played as one piece");
    }

    #[test]
    fn output_delay_is_trimmed_only_when_it_stays_high() {
        let t0 = std::time::Instant::now();
        let ms = |n: u64| t0 + std::time::Duration::from_millis(n);
        let mut trim = LatencyTrim::default();
        let high = FRAME_SAMPLES * 20; // 200 ms queued after a hiccup
        assert_eq!(trim.check(high, ms(0)), 0);
        assert_eq!(trim.check(FRAME_SAMPLES * 2, ms(100)), 0, "a brief swing resets the timer");
        assert_eq!(trim.check(high, ms(200)), 0);
        assert_eq!(trim.check(high, ms(600)), 0, "not yet half a second");
        let dropped = trim.check(high, ms(700));
        assert_eq!(high - dropped, TRIM_TO_SAMPLES, "back to 30 ms");
        assert_eq!(dropped % FRAME_SAMPLES, 0, "whole frames only");
        assert!(trim.fade_in);
        assert_eq!(trim.check(FRAME_SAMPLES * 5, ms(800)), 0, "normal level never trimmed");
    }

    #[test]
    fn playing_waits_for_the_cushion_and_idle_is_not_a_gap() {
        let t0 = std::time::Instant::now();
        let s = |n: u64| t0 + std::time::Duration::from_secs(n);
        let mut r = Refill::default();
        assert!(!r.ready(0, s(0)), "nothing queued: silence, not a gap");
        assert!(!r.ready(FRAME_SAMPLES, s(0)), "one frame is not yet the cushion");
        assert!(r.ready(REFILL_MIN, s(0)));
        assert!(r.fade_in, "starting again fades in");
        assert!(r.ready(FRAME_SAMPLES, s(0)), "once playing, a frame at a time is fine");
    }

    #[test]
    fn repeated_gaps_grow_the_cushion_and_a_steady_minute_shrinks_it() {
        let t0 = std::time::Instant::now();
        let s = |n: u64| t0 + std::time::Duration::from_secs(n);
        let mut r = Refill::default();
        assert!(r.ready(REFILL_MIN, s(0)));
        r.ran_dry(s(1));
        assert_eq!(r.target, REFILL_MIN, "a single gap keeps the cushion");
        assert!(!r.ready(FRAME_SAMPLES, s(1)), "refill after running dry");
        assert!(r.ready(REFILL_MIN, s(1)));
        for i in 0..10 {
            r.ran_dry(s(2 + i));
            assert!(r.ready(REFILL_MAX, s(2 + i)));
        }
        assert_eq!(r.target, REFILL_MAX, "bursty source: grown, but capped at 60 ms");
        assert!(REFILL_MAX < TRIM_ABOVE_SAMPLES, "the delay trim never fights the cushion");
        assert!(r.ready(FRAME_SAMPLES, s(80)));
        assert_eq!(r.target, REFILL_MAX - FRAME_SAMPLES, "a steady minute gives one frame back");
        r.ran_dry(s(200));
        assert_eq!(r.target, REFILL_MAX - FRAME_SAMPLES, "a gap long after the last one does not grow it");
    }

    #[test]
    fn backoff_wait_empties_a_full_ring() {
        let (mut producer, mut consumer) = RingBuffer::<f32>::new(FRAME_SAMPLES * 4);
        while producer.push(0.5).is_ok() {}
        assert!(producer.push(0.5).is_err(), "ring starts full, like the monitor ring of a missing device");

        let stop = Arc::new(AtomicBool::new(false));
        wait_discarding(Duration::from_millis(40), &mut consumer, &stop);

        assert!(consumer.is_empty(), "stale audio is discarded");
        assert!(producer.push(0.5).is_ok(), "the producer can write again");
    }

    #[test]
    fn backoff_wait_returns_early_when_stopped() {
        let (_producer, mut consumer) = RingBuffer::<f32>::new(FRAME_SAMPLES);
        let stop = Arc::new(AtomicBool::new(true));
        let t0 = std::time::Instant::now();
        wait_discarding(Duration::from_secs(5), &mut consumer, &stop);
        assert!(t0.elapsed() < Duration::from_secs(1));
    }
}
