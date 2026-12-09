//! Real Windows audio engine: constructs every DSP stage up front and
//! wires the mic pipeline over `dsp_core` ring buffers, starting the real
//! WASAPI threads via `audio-io`. Also constructs the BVC backend router
//! (Off/Hush/DeepFilterNet/Hush-bpo_v1).
//!
//! Echo removal (`crates/aec`) is wired in: the speaker pipeline copies the frames it plays into a ring, and the
//! mic pipeline subtracts their echo from the raw mic. The reference is taken from the pipeline output rather
//! than a WASAPI loopback tap (the loopback tap was unstable on real hardware), so it only cancels call audio
//! that ClearSpeak itself plays. `audio_io::loopback` still exists but is not used here.
//!
//! This entire module only exists on Windows (`#![cfg(windows)]`) because
//! it is the only place in this crate that touches `audio_io::capture` and
//! `audio_io::render`, both of which are themselves Windows-only
//! (`#![cfg(windows)]` in `audio-io` itself). On any other platform,
//! `main.rs` uses an inert `EngineHandles` with no threads at all instead
//! of calling into this module - see `main.rs`.
//!
//! # What has and hasn't been verified
//!
//! This module runs as `clearspeak-engine.exe` on real Windows machines with real WASAPI devices, the Hush
//! model and a VB-CABLE install, and has been used live (mic, virtual microphone, accent, transcript). Unit tests
//! cover the pure logic; device behaviour (Bluetooth dropouts, profile flips) is only ever seen on real hardware.

#![cfg(windows)]

use crate::settings::Settings;
use crate::shared::{DeviceList, DeviceOption, EngineHandles, LiveDeviceSwitcher, NoOpStage};
use anyhow::{Context, Result};
use audio_io::capture::MicCapture;
use audio_io::devices;
use audio_io::render::HardwareRender;
use dsp_core::{make_ring_buffer, run_if_enabled, Consumer, Producer, Stage, FRAME_SAMPLES};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

/// Frame deadline in nanoseconds (10ms @ 48kHz), used to classify realtime
/// status against measured processing-time percentiles.
const DEADLINE_NS: u64 = (FRAME_SAMPLES as u64 * 1_000_000_000) / dsp_core::SAMPLE_RATE_HZ as u64;

/// One end of a ring buffer, shared between the pipeline thread that reads/
/// writes it every frame and `LiveAudioSwitcher`, which replaces the whole
/// `Option` when the user picks a different device for that role. `rtrb`'s
/// `Consumer`/`Producer` are consumed by move and cannot be "reused" after
/// their paired half is dropped (see module docs below) - a device switch
/// always builds a brand new ring buffer pair and swaps this pointer to the
/// new half, never mutates the old one in place.
///
/// Locking here is a deliberate, small departure from this project's
/// otherwise strict "no locks on the realtime audio path" rule: device
/// switching is a rare, user-initiated action (not per-frame data), and the
/// critical section is a single `Option::as_mut()` + `pop`/`push` per
/// sample - not spinning, not blocking on I/O, and never contended except
/// for the brief instant a switch is in flight. This mirrors how
/// `dsp_core::SharedPreset`/`StageToggle` already accept a small amount of
/// non-realtime-pure plumbing for rare live-control-surface actions.
type SwapConsumer = Arc<Mutex<Option<Consumer<f32>>>>;
type SwapProducer = Arc<Mutex<Option<Producer<f32>>>>;

fn swap_consumer(initial: Option<Consumer<f32>>) -> SwapConsumer {
    Arc::new(Mutex::new(initial))
}

fn swap_producer(initial: Option<Producer<f32>>) -> SwapProducer {
    Arc::new(Mutex::new(initial))
}

/// Owns every device-role live handle that a GUI device-picker change can
/// individually stop/restart, plus the swappable ring-buffer ends the
/// permanently-running mic/speaker pipeline threads read/write through.
///
/// # Why this replaces the old "just keep it alive in a Vec" approach
///
/// An earlier `LiveHandle`/`BootstrapOutcome::live` existed for the *non*-
/// switchable roles this app used to have (the loopback tap, the speaker
/// path's fixed hardware render) - both have since been removed, so that
/// bucket no longer exists at all (see this module's top-of-file doc
/// comment). What remains is only the four genuinely switchable roles
/// below. A device picker change needs a named, individually-replaceable
/// slot per
/// role. `Mutex<Option<T>>` per role (rather than, say, an enum-keyed map)
/// was chosen because there are exactly four fixed, statically-known roles
/// with different concrete types (`MicCapture` for two of them,
/// `HardwareRender` for the other two) - a map would need a trait object or
/// an enum anyway, with no benefit over four plain named fields.
///
/// # The ring-buffer wrinkle
///
/// The mic pipeline thread (`spawn_mic_pipeline`) runs for the entire
/// process lifetime regardless of whether any device is configured for its
/// role yet - the speaker-outbound pipeline has been removed for this
/// session (see `start()`) -
/// this is what makes "select a virtual mic target for the first time
/// without ever having configured one" and "switch it live later" the same
/// code path. They read/write through the `SwapConsumer`/`SwapProducer`
/// handles below instead of owning a `Consumer`/`Producer` directly, so a
/// device switch can point them at a freshly-created ring buffer half
/// without the pipeline thread itself needing to know a switch happened.
/// Where the call audio comes from: a virtual cable's capture end (WASAPI), or the ClearSpeak driver's
/// "ClearSpeak Speaker" endpoint read back through `driver_speaker` (no second cable needed).
pub enum SpeakerSource {
    Wasapi(MicCapture),
    Driver(crate::driver_speaker::DriverSpeakerSource),
}

impl SpeakerSource {
    /// Starts the source picked as `id` (`driver_speaker::DRIVER_SPEAKER_ID` or a Windows capture endpoint id).
    fn start(id: &str, producer: Producer<f32>, counters: Arc<dsp_core::FrameCounters>) -> Result<Self> {
        if crate::driver_speaker::is_driver_speaker(id) {
            Ok(Self::Driver(crate::driver_speaker::DriverSpeakerSource::start(producer, counters)?))
        } else {
            Ok(Self::Wasapi(MicCapture::start_on_device_id_no_fallback(id, producer, counters)?))
        }
    }

    fn stop(self) {
        match self {
            Self::Wasapi(c) => c.stop(),
            Self::Driver(d) => d.stop(),
        }
    }
}

pub struct LiveAudioSwitcher {
    physical_mic: Mutex<Option<MicCapture>>,
    virtual_mic_render: Mutex<Option<HardwareRender>>,
    monitor_render: Mutex<Option<HardwareRender>>,
    speaker_capture: Mutex<Option<SpeakerSource>>,
    speaker_render: Mutex<Option<HardwareRender>>,
    /// Real speaker/headphone output chosen for the speaker path (`None` =
    /// system default). The speaker render only runs while a speaker source
    /// is selected (like the monitor), so selecting a source later needs this
    /// to know where to start it.
    real_speaker_output_id: Mutex<Option<String>>,
    /// Per-app capture of the call app (no cable or driver): feeds the caller path for recording and the transcript
    /// only. Never runs at the same time as `speaker_capture`.
    app_capture: Mutex<Option<audio_io::app_loopback::AppLoopbackTap>>,
    caller_from_app: Arc<std::sync::atomic::AtomicU32>,
    /// The call app process whose sound could not be copied (reported to the Admin Server once per process).
    app_capture_failed: std::sync::atomic::AtomicU32,
    /// A built-in phone call feeds the caller path (`set_phone_caller`): the cable / app capture waits meanwhile.
    phone_caller: std::sync::atomic::AtomicBool,
    /// The call audio source chosen in settings, restarted when the phone call ends.
    speaker_source_id: Mutex<Option<String>>,

    mic_in_swap: SwapConsumer,
    mic_out_swap: SwapProducer,
    monitor_out_swap: SwapProducer,
    speaker_in_swap: SwapConsumer,
    speaker_out_swap: SwapProducer,

    /// Shared with every MIC-path WASAPI thread this switcher (re)starts, so
    /// overrun/underrun telemetry keeps accumulating into the same counters
    /// across a live device switch rather than resetting.
    counters: Arc<dsp_core::FrameCounters>,
    /// Same idea, but for the speaker-outbound path's two roles - a
    /// SEPARATE counters instance from `counters` above, so the GUI can
    /// show each pipeline's drop/overrun/underrun telemetry independently
    /// rather than one merged number that can't tell you which direction
    /// is unhealthy.
    speaker_counters: Arc<dsp_core::FrameCounters>,
}

impl LiveAudioSwitcher {
    fn stop_and_replace_render(slot: &Mutex<Option<HardwareRender>>, new: Option<HardwareRender>) {
        let old = std::mem::replace(&mut *slot.lock().unwrap(), new);
        if let Some(old) = old {
            old.stop();
        }
    }

    fn stop_and_replace_speaker_source(slot: &Mutex<Option<SpeakerSource>>, new: Option<SpeakerSource>) {
        let old = std::mem::replace(&mut *slot.lock().unwrap(), new);
        if let Some(old) = old {
            old.stop();
        }
    }

    fn stop_and_replace_mic(slot: &Mutex<Option<MicCapture>>, new: Option<MicCapture>) {
        let old = std::mem::replace(&mut *slot.lock().unwrap(), new);
        if let Some(old) = old {
            old.stop();
        }
    }

    /// (Re)starts the render of the caller path on `device_id` (None = the real default speaker).
    fn start_speaker_render(&self, device_id: Option<String>) {
        let t = Instant::now();
        let (producer, consumer) = make_ring_buffer(2.0);
        let started = match device_id.as_deref() {
            Some(id) => HardwareRender::start_on_device_id(id, consumer, self.speaker_counters.clone()),
            None => match real_speaker_output(None) {
                Some(id) => HardwareRender::start_on_device_id(&id, consumer, self.speaker_counters.clone()),
                None => HardwareRender::start_default(consumer, self.speaker_counters.clone()),
            },
        };
        match started {
            Ok(render) => {
                *self.speaker_out_swap.lock().unwrap() = Some(producer);
                Self::stop_and_replace_render(&self.speaker_render, Some(render));
                log_switch("call audio output", device_id.as_deref(), t);
            }
            Err(e) => {
                crate::log_error!(
                    "[clearspeakrt] failed to switch real speaker output live to {device_id:?} \
                     ({e:#}); the previous speaker output (if any) keeps running."
                );
            }
        }
    }

    /// Stops the per-app caller capture, if running (and disconnects it from the caller path).
    fn stop_app_capture(&self) {
        let old = self.app_capture.lock().unwrap().take();
        if let Some(tap) = old {
            if self.speaker_capture.lock().unwrap().is_none() {
                *self.speaker_in_swap.lock().unwrap() = None;
            }
            self.caller_from_app.store(0, Ordering::Relaxed);
            tap.stop();
            crate::log_info!("[device] caller capture from the call app stopped");
        }
    }
}

impl LiveDeviceSwitcher for LiveAudioSwitcher {
    /// Restarts physical mic capture on `device_id` (or the system default
    /// if `None`), reconnecting the mic pipeline thread's input to a fresh
    /// ring buffer. The new capture is started (and its producer wired into
    /// `mic_in_swap`) *before* the old one is stopped, so the pipeline
    /// thread never sees a spurious "gone" gap wider than the time it takes
    /// WASAPI to open the new device.
    fn set_physical_mic(&self, device_id: Option<String>) {
        let t = Instant::now();
        let (producer, consumer) = make_ring_buffer(2.0);
        let started = match device_id.as_deref() {
            Some(id) => MicCapture::start_on_device_id_no_fallback(id, producer, self.counters.clone()),
            None => MicCapture::start_default(producer, self.counters.clone()),
        };
        match started {
            Ok(capture) => {
                *self.mic_in_swap.lock().unwrap() = Some(consumer);
                Self::stop_and_replace_mic(&self.physical_mic, Some(capture));
                log_switch("microphone", device_id.as_deref(), t);
            }
            Err(e) => {
                crate::log_error!(
                    "[clearspeakrt] failed to switch physical microphone live to {device_id:?} \
                     ({e:#}); the previous physical microphone (if any) keeps running."
                );
            }
        }
    }

    /// Restarts the virtual-mic-target render device, reconnecting the mic
    /// pipeline thread's `mic_out` output to a fresh ring buffer. `None`
    /// tears the render device down entirely (matching "no virtual mic
    /// target selected" at boot) - the mic pipeline thread keeps running
    /// (e.g. for the monitor path) but has nowhere configured to forward to.
    fn set_virtual_mic_target(&self, device_id: Option<String>) {
        let t = Instant::now();
        match device_id {
            Some(id) if is_driver_render(&id) => {
                *self.mic_out_swap.lock().unwrap() = None;
                Self::stop_and_replace_render(&self.virtual_mic_render, None);
                crate::log_info!("[device] cleaned voice goes to ClearSpeak Microphone through the driver (not played into ClearSpeak Speaker)");
            }
            Some(id) => {
                let (producer, consumer) = make_ring_buffer(2.0);
                match HardwareRender::start_on_device_id(&id, consumer, self.counters.clone()) {
                    Ok(render) => {
                        *self.mic_out_swap.lock().unwrap() = Some(producer);
                        Self::stop_and_replace_render(&self.virtual_mic_render, Some(render));
                        log_switch("cleaned-mic output", Some(&id), t);
                    }
                    Err(e) => {
                        crate::log_error!(
                            "[clearspeakrt] failed to switch virtual mic target live to '{id}' \
                             ({e:#}); the previous virtual mic target (if any) keeps running."
                        );
                    }
                }
            }
            None => {
                *self.mic_out_swap.lock().unwrap() = None;
                Self::stop_and_replace_render(&self.virtual_mic_render, None);
                crate::log_info!("[device] cleaned-mic output stopped");
            }
        }
    }

    /// Restarts the speaker-outbound path's capture device, reconnecting the
    /// speaker pipeline thread's input to a fresh ring buffer. `None` tears
    /// the capture device down entirely (matching "no speaker source
    /// selected" at boot) - the speaker pipeline thread keeps running but
    /// has nothing to read from.
    fn set_virtual_speaker_source(&self, device_id: Option<String>) {
        *self.speaker_source_id.lock().unwrap() = device_id.clone();
        if self.phone_caller.load(Ordering::Relaxed) {
            return; // started when the phone call ends
        }
        let t = Instant::now();
        match device_id {
            Some(id) => {
                let (producer, consumer) = make_ring_buffer(2.0);
                match SpeakerSource::start(&id, producer, self.speaker_counters.clone()) {
                    Ok(capture) => {
                        // A cable or the driver now carries the call audio: the per-app copy is not needed.
                        self.stop_app_capture();
                        *self.speaker_in_swap.lock().unwrap() = Some(consumer);
                        Self::stop_and_replace_speaker_source(&self.speaker_capture, Some(capture));
                        log_switch("call audio source", Some(&id), t);
                        if self.speaker_render.lock().unwrap().is_none() {
                            let output = self.real_speaker_output_id.lock().unwrap().clone();
                            self.set_real_speaker_output(output);
                        }
                    }
                    Err(e) => {
                        crate::log_error!(
                            "[clearspeakrt] failed to switch speaker-source capture live to '{id}' \
                             ({e:#}); the previous speaker-source device (if any) keeps running."
                        );
                    }
                }
            }
            None => {
                *self.speaker_in_swap.lock().unwrap() = None;
                Self::stop_and_replace_speaker_source(&self.speaker_capture, None);
                *self.speaker_out_swap.lock().unwrap() = None;
                Self::stop_and_replace_render(&self.speaker_render, None);
                crate::log_info!("[device] call audio path stopped");
            }
        }
    }

    /// Restarts the speaker-outbound path's render device (the user's real
    /// physical speakers/headphones), reconnecting the speaker pipeline
    /// thread's output to a fresh ring buffer. `None` means "system default
    /// output device" (matching `physical_mic`'s own convention), not
    /// "disabled" - there's always a sensible real device to fall back to.
    fn set_real_speaker_output(&self, device_id: Option<String>) {
        *self.real_speaker_output_id.lock().unwrap() = device_id.clone();
        // No speaker source selected: nothing to play, so no render thread
        // either (it would only write silence and report underruns). It is
        // started by `set_virtual_speaker_source` once a source is picked.
        if self.speaker_capture.lock().unwrap().is_none() && !self.phone_caller.load(Ordering::Relaxed) {
            return;
        }
        self.start_speaker_render(device_id);
    }

    fn set_phone_caller(&self, caller: Option<dsp_core::Consumer<f32>>) -> bool {
        match caller {
            Some(c) => {
                self.stop_app_capture();
                self.phone_caller.store(true, Ordering::Relaxed);
                // The cable / driver capture rests during the call: its sound has nowhere to go meanwhile.
                Self::stop_and_replace_speaker_source(&self.speaker_capture, None);
                *self.speaker_in_swap.lock().unwrap() = Some(c);
                let output = self.real_speaker_output_id.lock().unwrap().clone();
                self.start_speaker_render(output);
                crate::log_info!("[device] phone call: the caller goes through ClearSpeak's call audio path");
            }
            None => {
                if !self.phone_caller.swap(false, Ordering::Relaxed) {
                    return true;
                }
                *self.speaker_in_swap.lock().unwrap() = None;
                *self.speaker_out_swap.lock().unwrap() = None;
                Self::stop_and_replace_render(&self.speaker_render, None);
                crate::log_info!("[device] phone call over: call audio path back to its own source");
                let source = self.speaker_source_id.lock().unwrap().clone();
                if source.is_some() {
                    self.set_virtual_speaker_source(source);
                }
            }
        }
        true
    }

    /// Restarts the monitor render device, reconnecting the mic pipeline
    /// thread's monitor output to a fresh ring buffer. `None` tears the
    /// monitor render device down entirely.
    fn set_monitor_device(&self, device_id: Option<String>) {
        let t = Instant::now();
        match device_id {
            Some(id) => {
                let (producer, consumer) = make_ring_buffer(2.0);
                match HardwareRender::start_on_device_id_or_default(&id, consumer, self.counters.clone()) {
                    Ok(render) => {
                        *self.monitor_out_swap.lock().unwrap() = Some(producer);
                        Self::stop_and_replace_render(&self.monitor_render, Some(render));
                        log_switch("monitor", Some(&id), t);
                    }
                    Err(e) => {
                        crate::log_error!(
                            "[clearspeakrt] failed to switch monitor output live to '{id}' ({e:#}); \
                             the previous monitor output (if any) keeps running."
                        );
                    }
                }
            }
            None => {
                *self.monitor_out_swap.lock().unwrap() = None;
                Self::stop_and_replace_render(&self.monitor_render, None);
                crate::log_info!("[device] monitor stopped");
            }
        }
    }

    fn set_caller_app(&self, pid: Option<u32>) {
        if self.phone_caller.load(Ordering::Relaxed) {
            return; // the built-in phone is the call source
        }
        if self.speaker_capture.lock().unwrap().is_some() {
            self.stop_app_capture();
            return; // a cable or the driver is the call source
        }
        let current = self.app_capture.lock().unwrap().as_ref().map(|t| (t.pid(), t.is_finished()));
        match (pid, current) {
            (Some(p), Some((running, false))) if p == running => {} // already capturing it
            (Some(p), _) => {
                self.stop_app_capture();
                let (producer, consumer) = make_ring_buffer(2.0);
                match audio_io::app_loopback::AppLoopbackTap::start(p, producer, self.speaker_counters.clone()) {
                    Ok(tap) => {
                        *self.speaker_in_swap.lock().unwrap() = Some(consumer);
                        *self.app_capture.lock().unwrap() = Some(tap);
                        self.caller_from_app.store(p, Ordering::Relaxed);
                        crate::log_info!("[device] caller captured from the call app (process {p}): recorded and transcribed, not replayed");
                    }
                    Err(e) => {
                        crate::log_error!("[device] could not capture the call app's sound (process {p}): {e:#}");
                        if self.app_capture_failed.swap(p, Ordering::Relaxed) != p {
                            let why = format!("Windows refused to copy the call app's sound, so the caller is not recorded ({e:#})");
                            crate::server_link::outbox::add("error", crate::server_link::events::error("recording.caller_capture", &why));
                        }
                    }
                }
            }
            (None, Some(_)) => self.stop_app_capture(),
            (None, None) => {}
        }
    }

    fn enumerate_devices(&self) -> DeviceList {
        enumerate_devices()
    }
}

/// Result of starting the engine: the shared toggle/metrics handles for the
/// GUI, the enumerated device lists for the two device pickers, and any
/// non-fatal startup warnings. Every real OS thread handle this engine
/// starts is already kept alive by `handles.device_switcher`'s own fields
/// (`LiveAudioSwitcher`'s `Mutex<Option<...>>`s) for the process lifetime -
/// there is no longer a separate "misc handles" bucket here (there used to
/// be one, `live: Vec<LiveHandle>`, for the loopback tap and the fixed
/// speaker-outbound hardware render; both were removed, so it would always
/// have been empty).
pub struct BootstrapOutcome {
    pub handles: EngineHandles,
    pub devices: DeviceList,
}

/// The ClearSpeak (or old ClearNAI) driver's own speaker endpoint. The cleaned voice reaches "ClearSpeak Microphone"
/// through the driver pipe (`driver_pipe::DriverSink`), so it is never also played into this endpoint: that is
/// "ClearSpeak Speaker", where call apps' audio comes from, and the voice would come back in the user's headset.
fn is_driver_render(id: &str) -> bool {
    devices::list_render_devices()
        .map(|l| l.iter().any(|(i, label)| i == id && crate::device_rules::is_our_driver(label)))
        .unwrap_or(false)
}

/// The real output for the call audio. `None` (system default) is resolved here when the default is a virtual device:
/// with call apps set to play into "ClearSpeak Speaker" (or a cable), that is easily made the Windows default too, and
/// playing the cleaned call there would loop it back into its own source. Uses the first real output instead.
fn real_speaker_output(requested: Option<String>) -> Option<String> {
    if requested.is_some() {
        return requested;
    }
    let render = devices::list_render_devices().unwrap_or_default();
    let default = devices::default_render_device_id()?;
    let label = render.iter().find(|(id, _)| *id == default).map(|(_, l)| l.clone()).unwrap_or_default();
    if !crate::device_rules::is_virtual_label(&label) {
        return None;
    }
    let real = render.into_iter().find(|(_, l)| !crate::device_rules::is_virtual_label(l));
    match &real {
        Some((_, l)) => crate::log_info!("[device] Windows default output '{label}' is virtual; call audio plays on '{l}'"),
        None => crate::log_error!("[device] Windows default output '{label}' is virtual and no real output was found"),
    }
    real.map(|(id, _)| id)
}

/// Enumerates render/capture devices for the GUI's device pickers. Returns
/// empty lists (never an error to the caller) if enumeration itself fails -
/// the GUI must still come up, just with no devices to pick from.
pub fn enumerate_devices() -> DeviceList {
    let render = devices::list_render_devices()
        .unwrap_or_else(|e| {
            crate::log_error!("[clearspeakrt] WARNING: failed to enumerate render devices: {e:#}");
            Vec::new()
        })
        .into_iter()
        .map(|(id, label)| DeviceOption { id, label })
        .collect();
    let mut capture: Vec<DeviceOption> = devices::list_capture_devices()
        .unwrap_or_else(|e| {
            crate::log_error!("[clearspeakrt] WARNING: failed to enumerate capture devices: {e:#}");
            Vec::new()
        })
        .into_iter()
        .map(|(id, label)| DeviceOption { id, label })
        .collect();
    // Call audio straight from the ClearSpeak driver (no second cable), when the installed driver can pass it on.
    if crate::driver_speaker::available() {
        capture.push(DeviceOption {
            id: crate::driver_speaker::DRIVER_SPEAKER_ID.to_string(),
            label: crate::driver_speaker::DRIVER_SPEAKER_LABEL.to_string(),
        });
    }
    DeviceList {
        render,
        capture,
        default_render: devices::default_render_device_id(),
        default_capture: devices::default_capture_device_id(),
    }
}

/// Auto-selects the "virtual mic target" render device only if exactly one
/// render endpoint looks like a VB-Cable-style "CABLE Input" - see
/// `docs/VIRTUAL_DEVICES.md`. Ambiguous (zero or more than one match) means
/// no safe default exists and the user must choose explicitly.
pub fn default_virtual_mic_target(list: &DeviceList) -> Option<String> {
    let mut matches = list
        .render
        .iter()
        .filter(|d| devices::name_contains_cable_input(&d.label));
    let first = matches.next()?;
    if matches.next().is_some() {
        None
    } else {
        Some(first.id.clone())
    }
}

/// Starts the full engine: loads BVC (or falls back to a real no-op stage,
/// honestly reflected in `EngineHandles::mic_bvc_available`/
/// `speaker_bvc_available`), constructs every
/// DSP stage up front (regardless of initial toggle state), wires the three
/// required pipelines, and starts their WASAPI threads.
///
/// `virtual_mic_target_id` is the user-selected (or auto-detected) device id
/// and `virtual_speaker_source_id` the user-selected one (never auto-detected,
/// see `main.rs::bootstrap`) for the two virtual-cable
/// roles described in `docs/VIRTUAL_DEVICES.md`. Either may be `None`, in
/// which case the corresponding half of the pipeline is not started and a
/// warning is added to `BootstrapOutcome`'s handles - this is not an error,
/// since a first-time user has not necessarily installed/configured virtual
/// cables yet. `real_speaker_output_id` is the speaker-outbound path's
/// render target (the user's real physical speakers/headphones) - `None`
/// means the system default output device, NOT "disabled" (unlike the two
/// virtual-cable ids above, there's always a sensible real device to fall
/// back to).
/// Runs one model/stage load and logs how long it took and whether it worked: slow PCs and broken installs show up
/// in the log as a slow or failed line here.
fn timed_load<T, E: std::fmt::Display>(what: &str, load: impl FnOnce() -> std::result::Result<T, E>) -> std::result::Result<T, E> {
    let t = Instant::now();
    let r = load();
    let ms = t.elapsed().as_millis();
    match &r {
        Ok(_) => crate::log_info!("[startup] {what} loaded in {ms} ms"),
        Err(e) => crate::log_error!("[startup] {what} failed to load after {ms} ms: {e:#}"),
    }
    r
}

/// The result of a live device switch, with how long opening the new device took.
fn log_switch(role: &str, id: Option<&str>, t: Instant) {
    crate::log_info!(
        "[device] {role} now on {} (opened in {} ms)",
        id.unwrap_or("the Windows default"),
        t.elapsed().as_millis()
    );
}

pub fn start(
    bvc_assets_dir: &Path,
    settings: &Settings,
    devices_list: DeviceList,
    virtual_mic_target_id: Option<&str>,
    virtual_speaker_source_id: Option<&str>,
    real_speaker_output_id: Option<&str>,
) -> Result<BootstrapOutcome> {
    let engine_started = Instant::now();
    let mut warnings = Vec::new();

    // --- BVC: one real load attempt per independent pipeline instance. ---
    // `bvc_assets_dir` is `setup::app_data_dir()` (`%LOCALAPPDATA%\ClearSpeak`),
    // where `main.rs::bootstrap` has already self-extracted the embedded
    // `weya_nc.dll` + model bundle via `setup::ensure_bvc_assets_extracted`
    // before calling here - no more "next to the exe" file placement.
    // Mic-path BVC gates the GUI's single "BVC" toggle and its availability
    // flag; the speaker-path instance is wholly independent (its own DLL
    // session), matching the project's "always construct every stage, even
    // ones behind a toggle that starts off" rule, and its own honest
    // fallback if loading fails a second time (e.g. DLL present but a
    // transient session-creation failure) is a plain no-op, not a crash.
    // Noise reduction strength of the mic path: shared with the window (the pick list), read by both mic Hush
    // stages once per frame. Wired into `handles` below.
    let mic_nr_strength = dsp_core::SharedPreset::new(settings.mic_nr_strength);
    let mic_bvc_load = timed_load("mic Hush (BVC)", || bvc_hush::HushBvcStage::try_load(bvc_assets_dir));
    let (mic_bvc_available, mic_bvc_unavailable_reason) = match &mic_bvc_load {
        Ok(_) => (true, None),
        Err(e) => (false, Some(e.to_string())),
    };
    // BVC calls into a closed-source DLL (`weya_nc.dll`) this crate does not
    // control. Real hardware finding: the mic pipeline thread can stop
    // draining its ring buffer entirely for a minute-plus with no error
    // from the WASAPI capture thread at all - i.e. something in the
    // pipeline blocked forever rather than erroring, and BVC's FFI call is
    // the only link in the chain that isn't our own pure-Rust code. Wrap it
    // in a `WatchdogStage` so a wedged call gets a bounded timeout instead
    // of freezing the whole pipeline thread silently and permanently.
    //
    // Real, second hardware finding (this session): 500ms was too generous
    // once a SECOND, independent Hush session (the speaker path's own
    // instance) exists and runs concurrently with the mic path's -
    // `WatchdogStage::process` blocks the CALLING pipeline thread for up to
    // this whole duration on every single frame while waiting on the
    // worker-thread round trip (see `watchdog.rs`'s docs), so a genuinely
    // struggling backend (two closed-source DLL sessions competing for CPU)
    // can stall EITHER pipeline thread for up to 500ms repeatedly - long
    // enough that it stops draining its own mic/speaker capture ring buffer
    // in time, which is exactly the "ring buffer full, dropping frame"
    // flood observed live on both paths simultaneously. Tightened to 50ms:
    // still 5x the 10ms budget (room for real, ordinary DLL slowness), but
    // `MAX_CONSECUTIVE_TIMEOUTS` (3) now trips after 150ms of real stalling
    // instead of 1.5 real seconds, and once tripped the backend is
    // permanently bypassed (no more worker-thread round trips at all) -
    // stopping the compounding pileup far sooner than before.
    const BVC_WATCHDOG_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(50);
    // Wrapped in a `WatchdogStage` for the same real reason every other BVC
    // backend in this file is: this is a closed-source DLL call, and real
    // hardware testing found it can block the pipeline thread entirely, for
    // a minute-plus, with no error. Removing the watchdog entirely (an
    // earlier revision of this code briefly did) traded that bounded-time
    // guarantee away just to fix a real but separate problem: once tripped,
    // the watchdog bypasses the backend permanently and silently, with
    // nothing surfaced outside `dsp_core` - so the GUI's "BVC: on" toggle
    // kept reading "on" even after Hush had stopped actually running,
    // making a real-world listening test impossible to trust. The actual
    // fix is `mic_hush_status` below: a `dsp_core::WatchdogStatus` handle
    // captured from the real stage BEFORE it's boxed and moved into the
    // pipeline, read by the GUI (see `EngineHandles::mic_hush_bypassed`) so
    // a genuinely stalled-and-bypassed Hush is reported honestly instead of
    // silently misrepresented as still running.
    // `None` when no real backend loaded at all (nothing to ever bypass -
    // `mic_bvc_available` already covers that case honestly); `Some` only
    // when a real `HushBvcStage` is actually running behind the watchdog.
    let mut mic_hush_status: Option<dsp_core::WatchdogStatus> = None;
    let mic_hush_stage: Box<dyn Stage> = match mic_bvc_load {
        Ok(mut stage) => {
            stage.set_strength_source(mic_nr_strength.clone());
            let watchdog = dsp_core::WatchdogStage::new(
                "mic BVC",
                Box::new(stage),
                BVC_WATCHDOG_TIMEOUT,
                |msg| crate::log_error!("[clearspeakrt] {msg}"),
                || Box::new(audio_io::mmcss::elevate_current_thread()),
            );
            mic_hush_status = Some(watchdog.status());
            Box::new(watchdog)
        }
        Err(_) => Box::new(NoOpStage("BVC (unavailable)")),
    };

    // --- DeepFilterNet: real, official model (see
    // `noise_engine::load_bundled_deep_filter`'s docs for its verified
    // provenance), same generic noise/other-voice suppression category as
    // Hush, a different architecture/model. Loads a real ONNX graph via
    // `tract` (pure Rust, no external DLL) - construction can genuinely
    // fail (bad/missing bundled bytes, a `tract` runtime error), so this
    // follows the exact same "construct once at startup, honest fallback,
    // never crash the app over an optional backend" pattern as Hush above.
    let (mic_deep_filter_available, mic_deep_filter_unavailable_reason, mic_deep_filter_stage): (bool, Option<String>, Box<dyn Stage>) =
        match timed_load("mic DeepFilterNet", noise_engine::load_bundled_deep_filter) {
            Ok(engine) => (
                true,
                None,
                Box::new(dsp_core::WatchdogStage::new(
                    "mic DeepFilterNet",
                    Box::new(engine),
                    BVC_WATCHDOG_TIMEOUT,
                    |msg| crate::log_error!("[clearspeakrt] {msg}"),
                    || Box::new(audio_io::mmcss::elevate_current_thread()),
                )),
            ),
            Err(e) => (
                false,
                Some(format!("DeepFilterNet failed to load ({e:#}); this BVC option is unavailable.")),
                Box::new(NoOpStage("BVC DeepFilterNet (unavailable)")),
            ),
        };

    // --- Hush (bpo_v1): a real fine-tune of Hush's own upstream checkpoint
    // (pulp-vision/Hush, `deployment/models/model_best.ckpt`), NOT a
    // separate architecture - see `bvc_hush::BPO_V1_MODEL_BUNDLE_FILE_NAME`'s
    // docs. Loaded through `HushBvcStage::try_load_with_model`, reusing the
    // SAME already-extracted `weya_nc.dll` as the default mic Hush instance
    // above but pointing `weya_nc_model_load_from_path` at the different
    // bundle. Safe to share the DLL module here (unlike the mic/speaker
    // split, which needs two distinct on-disk DLL copies) because this
    // instance and the default mic Hush instance never run concurrently -
    // the BVC router dispatches to exactly one of them per frame, on the
    // one mic pipeline thread. Added alongside, never replacing, the
    // default `Hush` option above - both independently selectable.
    let mic_hush_bpo_v1_load = timed_load("mic Hush bpo_v1", || {
        bvc_hush::HushBvcStage::try_load_with_model(
            bvc_assets_dir,
            bvc_hush::DLL_FILE_NAME,
            bvc_hush::BPO_V1_MODEL_BUNDLE_FILE_NAME,
        )
    });
    let (mic_bpo_v1_available, mic_bpo_v1_unavailable_reason) = match &mic_hush_bpo_v1_load {
        Ok(_) => (true, None),
        Err(e) => (false, Some(e.to_string())),
    };
    // Same watchdog + observable-status pattern as `mic_hush_stage` above,
    // for the same closed-source-DLL reason.
    let mut mic_bpo_v1_status: Option<dsp_core::WatchdogStatus> = None;
    let mic_bpo_v1_stage: Box<dyn Stage> = match mic_hush_bpo_v1_load {
        Ok(mut stage) => {
            stage.set_strength_source(mic_nr_strength.clone());
            let watchdog = dsp_core::WatchdogStage::new(
                "mic Hush (bpo_v1)",
                Box::new(stage),
                BVC_WATCHDOG_TIMEOUT,
                |msg| crate::log_error!("[clearspeakrt] {msg}"),
                || Box::new(audio_io::mmcss::elevate_current_thread()),
            );
            mic_bpo_v1_status = Some(watchdog.status());
            Box::new(watchdog)
        }
        Err(_) => Box::new(NoOpStage("BVC Hush bpo_v1 (unavailable)")),
    };

    // --- Speaker-path BVC: Off/Hush/DeepFilterNet only (see
    // `tse_engine::SpeakerBvcBackend`'s docs). Each
    // backend is its OWN independent instance from the mic path's - Hush
    // via `SPEAKER_DLL_FILE_NAME` (a second on-disk DLL copy, already
    // self-extracted by `setup::ensure_bvc_assets_extracted` specifically
    // for this), DeepFilterNet via a second `load_bundled_deep_filter()`
    // call (a fresh parse, no shared global state) - so a failure or a
    // wedged call on one path never affects the other.
    let speaker_nr_strength = dsp_core::SharedPreset::new(settings.speaker_nr_strength);
    let speaker_bvc_load = timed_load("caller Hush (BVC)", || {
        bvc_hush::HushBvcStage::try_load_named(bvc_assets_dir, bvc_hush::SPEAKER_DLL_FILE_NAME).map(|mut stage| {
            // Caller strength is its own setting (default Gentle), not the mic's.
            stage.set_strength_source(speaker_nr_strength.clone());
            stage
        })
    });
    let (speaker_bvc_available, speaker_bvc_unavailable_reason) = match &speaker_bvc_load {
        Ok(_) => (true, None),
        Err(e) => (false, Some(e.to_string())),
    };
    let speaker_hush_stage: Box<dyn Stage> = match speaker_bvc_load {
        Ok(stage) => Box::new(dsp_core::WatchdogStage::new(
            "speaker BVC (Hush)",
            Box::new(stage),
            BVC_WATCHDOG_TIMEOUT,
            |msg| crate::log_error!("[clearspeakrt] {msg}"),
            || Box::new(audio_io::mmcss::elevate_current_thread()),
        )),
        Err(_) => Box::new(NoOpStage("Speaker BVC Hush (unavailable)")),
    };

    let (speaker_deep_filter_available, speaker_deep_filter_unavailable_reason, speaker_deep_filter_stage): (
        bool,
        Option<String>,
        Box<dyn Stage>,
    ) = match timed_load("caller DeepFilterNet", noise_engine::load_bundled_deep_filter) {
        Ok(engine) => (
            true,
            None,
            Box::new(dsp_core::WatchdogStage::new(
                "speaker BVC (DeepFilterNet)",
                Box::new(engine),
                BVC_WATCHDOG_TIMEOUT,
                |msg| crate::log_error!("[clearspeakrt] {msg}"),
                || Box::new(audio_io::mmcss::elevate_current_thread()),
            )),
        ),
        Err(e) => (
            false,
            Some(format!("DeepFilterNet failed to load ({e:#}); this BVC option is unavailable.")),
            Box::new(NoOpStage("Speaker BVC DeepFilterNet (unavailable)")),
        ),
    };

    // Owned by `handles.bvc_backend` (set below) and cloned into the
    // router - both sides must observe the same atomic for a live GUI
    // backend switch to actually take effect, mirroring exactly how
    // `mic_studio_preset` is shared between `EngineHandles` and the mic
    // pipeline thread's live preset-swap logic further down this file.
    let bvc_backend_selector = dsp_core::SharedPreset::new(settings.mic_bvc_backend);
    let mic_bvc_stage: Box<dyn Stage> = Box::new(tse_engine::BvcRouterStage::new(
        bvc_backend_selector.clone(),
        mic_hush_stage,
        mic_deep_filter_stage,
        mic_bpo_v1_stage,
    ));
    // --- Speaker-outbound (Pipeline 2) BVC router: Off/Hush/DeepFilterNet,
    // built from the two independent instances constructed above. ---
    let speaker_bvc_backend_selector = dsp_core::SharedPreset::new(settings.speaker_bvc_backend);
    let speaker_bvc_stage: Box<dyn Stage> = Box::new(tse_engine::SpeakerBvcRouterStage::new(
        speaker_bvc_backend_selector.clone(),
        speaker_hush_stage,
        speaker_deep_filter_stage,
    ));

    // --- Noise: RNNoise for both paths, each its own independent instance
    // (no shared state between the mic and speaker paths' stages). ---
    let mic_noise_stage: Box<dyn Stage> =
        timed_load("mic RNNoise", || noise_engine::build(noise_engine::NoiseEngineKind::RnNoise, None))
            .context("constructing mic-path RNNoise stage")?;
    let speaker_noise_stage: Box<dyn Stage> =
        timed_load("caller RNNoise", || noise_engine::build(noise_engine::NoiseEngineKind::RnNoise, None))
            .context("constructing speaker-path RNNoise stage")?;

    // --- Voice Gate: cheap, real-time volume-based background-voice
    // suppression - see `dsp_core::VoiceGateStage`'s docs. Must run FIRST
    // in the pipeline (before `AutoGainStage`, which always runs
    // unconditionally at the very top of `spawn_mic_pipeline`'s loop) - AGC
    // boosts any quiet frame, including quiet background chatter, up
    // toward its target level, which would erase the loudness contrast
    // this stage needs. ---
    let mic_voice_gate_stage: Box<dyn Stage> = Box::new(dsp_core::VoiceGateStage::new());

    // --- Studio: constructed from the persisted preset preference (default
    // `Natural`, the gentlest of the three active presets - see
    // `settings::default_studio_preset`). Both mic and speaker paths now get
    // their own independent Studio stage; live preset changes are handled by
    // each pipeline thread swapping in a freshly-constructed `StudioStage`
    // when its `SharedPreset` changes (see the mic/speaker pipeline loops
    // below) - `StudioStage` itself has no live "change preset" method. ---
    let mic_studio_stage: Box<dyn Stage> = Box::new(studio_dsp::StudioStage::new(
        crate::shared::studio_preset_from_index(settings.mic_studio_preset),
    ));
    let speaker_studio_stage: Box<dyn Stage> = Box::new(studio_dsp::StudioStage::new(
        crate::shared::studio_preset_from_index(settings.speaker_studio_preset),
    ));

    let mut handles = EngineHandles::new_from_settings(
        settings,
        mic_bvc_available,
        mic_bvc_unavailable_reason,
        speaker_bvc_available,
        speaker_bvc_unavailable_reason,
        speaker_deep_filter_available,
        speaker_deep_filter_unavailable_reason,
        Vec::new(),
        mic_deep_filter_available,
        mic_deep_filter_unavailable_reason,
        mic_bpo_v1_available,
        mic_bpo_v1_unavailable_reason,
    );
    handles.mic_nr_strength = mic_nr_strength.clone();
    handles.speaker_nr_strength = speaker_nr_strength.clone();
    // See `bvc_backend_selector`'s docs above - overwrite the freshly
    // constructed (otherwise-unread) `SharedPreset` `new_from_settings`
    // builds internally with the one actually shared with the router, the
    // same "construct inert, then wire the real thing" pattern already used
    // for `device_switcher` below.
    handles.bvc_backend = bvc_backend_selector;
    handles.speaker_bvc_backend = speaker_bvc_backend_selector;
    // See `mic_hush_status`/`mic_bpo_v1_status`'s docs - wire in the real
    // watchdog status handles captured when each `HushBvcStage` was
    // actually constructed above, same "construct inert, then wire the
    // real thing" pattern.
    handles.mic_hush_status = mic_hush_status;
    handles.mic_bpo_v1_status = mic_bpo_v1_status;

    // Accent conversion: the stage goes into the mic pipeline (after BVC, before AutoGain; a single atomic load
    // when Off), the worker thread and the (large) model bundle are only touched once a voice is selected.
    let accent_stage = {
        let app_data = bvc_assets_dir.to_path_buf();
        let mut cfg = accent_onnx::pipeline::AccentConfig::new(crate::setup::onnxruntime_dll_path(bvc_assets_dir));
        cfg.initial_voice = settings.accent_effective_voice();
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        if std::env::var_os("CLEARSPEAK_ACCENT_THREADS").is_none() {
            cfg.threads = accent_onnx::pipeline::accent_threads_for_budget(cores, settings.cpu_limit_tenths);
        }
        crate::log_info!(
            "[clearspeakrt] detected {cores} logical cores; CPU limit {}; accent ORT threads = {}",
            crate::settings::cpu_limit_label(settings.cpu_limit_tenths),
            cfg.threads
        );
        cfg.prepare_models = Some(Box::new(move || {
            let target = crate::setup::accent_models_dir(&app_data);
            crate::setup::ensure_accent_models(crate::setup::accent_models_source_dir().as_deref(), &target)
                .map(|_| target)
                .map_err(|e| format!("{e:#}"))
        }));
        let (stage, accent_handle) = accent_onnx::pipeline::start(cfg);
        handles.accent = accent_handle;
        stage
    };

    // Male / female detection for the Accent voice "Auto": a pure tap right before Accent. Off (one atomic load per
    // frame, nothing loaded) until `host::run_voice_auto` switches it on while Accent runs in Auto.
    let gender_stage = {
        let (stage, h) = gender::pipeline::start(gender::pipeline::GenderConfig {
            models_dir: None,
            onnxruntime_dll: crate::setup::onnxruntime_dll_path(bvc_assets_dir),
            known: None,
            enabled: false,
        });
        *handles.voice_auto.detector.lock().unwrap() = Some(h);
        stage
    };

    // Live transcript, two sides: the agent tap (never changes the audio) sits right before the Accent stage, the
    // caller tap in the call-audio thread after its cleanup. Lines are labelled by stream, so who spoke is exact. The
    // speech model is loaded lazily the first time the toggle is switched on.
    let (transcript_stage, caller_transcript_stage) = {
        let mut cfg = asr_onnx::pipeline::TranscriptConfig::new(crate::setup::onnxruntime_dll_path(bvc_assets_dir));
        cfg.initial_enabled = settings.transcript_on;
        crate::log_info!("[clearspeakrt] transcript ORT threads = {}", cfg.threads);
        let dir = crate::setup::app_data_dir().join("transcripts");
        let gone = crate::transcript_files::delete_older_than(&dir, settings.transcript_keep_days, std::time::SystemTime::now());
        if gone > 0 {
            crate::log_info!("[transcript] deleted {gone} saved transcript file(s) older than {} days", settings.transcript_keep_days);
        }
        cfg.save_dir = Some(dir);
        let (agent, caller, transcript_handle) = asr_onnx::pipeline::start_two_sided(cfg);
        // Automatic call recording: the speech model is loaded now, so a call's first words are not lost to loading.
        transcript_handle.set_preload(settings.record_calls);
        transcript_handle.set_call_mode(settings.record_calls);
        handles.transcript = transcript_handle;
        (agent, caller)
    };

    // Call audio recording: the agent tap at the very end of the mic chain (what the caller heard), the caller tap at
    // the end of the call-audio chain (what the agent heard). Both only copy the frame.
    let (recorder_agent_tap, recorder_caller_tap) = {
        let (agent, caller, recorder) = crate::call_recorder::start();
        recorder.set_armed(settings.record_calls);
        handles.recorder = recorder;
        (agent, caller)
    };

    // --- Ring buffers. 2 seconds of headroom at 48kHz is generous relative
    // to the 10ms frame size; sized once here, never resized (a live device
    // switch later builds a brand new pair - see `LiveAudioSwitcher`). ---
    let (mic_in_p, mic_in_c) = make_ring_buffer(2.0);

    // --- Pipeline 1 (mic): real physical mic -> ring buffer. Uses the
    // user-selected physical capture device (`settings.physical_mic_device_id`,
    // e.g. a Bluetooth headset mic instead of a built-in mic) if one was
    // chosen, mirroring exactly how `virtual_mic_target_id`/
    // `default_virtual_mic_target` pick between "auto/default" (`None`) and
    // "a specific device" (`Some(id)`) elsewhere in this function. Picking a
    // *different* device later in the GUI now takes effect live, via
    // `LiveAudioSwitcher::set_physical_mic` - this initial start is only
    // "next launch" in the sense that the persisted *starting* selection is
    // read once, here. ---
    // The agent's chosen microphone only, never another in its place: one that is not connected yet (a headset
    // switched on after Windows started ClearSpeak) is waited for, the window says "not connected", and it is used
    // the moment it connects, also on another USB port or re-paired (found by name). Before, a missing headset at
    // start meant the default mic for the whole session, while the picker still showed the headset.
    let physical_mic_id = settings.physical_mic_device_id.clone();
    // Hidden test microphone (CLEARSPEAK_TEST_MIC, see test_input.rs): for machines with no microphone, e.g. the test VM.
    let mic_capture = match crate::test_input::from_env() {
        Some(source) => {
            crate::test_input::start(source, mic_in_p);
            None
        }
        None => Some(match physical_mic_id.as_deref() {
            Some(id) => MicCapture::start_on_device_id_no_fallback(id, mic_in_p, handles.counters.clone())
                .context("starting mic capture on the selected physical microphone device")?,
            None => MicCapture::start_default(mic_in_p, handles.counters.clone()).context("starting default mic capture")?,
        }),
    };

    // --- Monitor (diagnostic/testing-only): an optional second, independent
    // render path that receives a *copy* of the mic pipeline's final
    // processed frame, wholly separate from the virtual-mic-target pipeline.
    // Only started at all if the user has selected a monitor output device;
    // see `spawn_mic_pipeline` for where the frame is actually copied to
    // both downstream producers (the SPSC ring buffers used throughout this
    // crate cannot fan a single one out to two consumers, hence a wholly
    // separate ring buffer pair here). ---
    // Only while "Hear my processed mic" is on: an open stream on a Bluetooth headset that is not being used still
    // holds it (and can keep it in the wrong profile). The GUI starts and stops it with the toggle.
    let monitor_id = settings.monitor_device_id.as_deref().filter(|_| settings.monitor_enabled);
    let (monitor_render, monitor_out_p) = match monitor_id {
        Some(id) => {
            let (p, c) = make_ring_buffer(2.0);
            match HardwareRender::start_on_device_id_or_default(id, c, handles.counters.clone()) {
                Ok(render) => (Some(render), Some(p)),
                Err(e) => {
                    // Exactly as graceful as the "no virtual mic target
                    // selected" case below: a monitor device that fails to
                    // open must never take down the rest of the pipeline.
                    warnings.push(format!(
                        "Monitor output device could not be started ({e:#}); local monitoring \
                         is unavailable, but the rest of the pipeline is unaffected."
                    ));
                    (None, None)
                }
            }
        }
        None => (None, None),
    };

    // --- Pipeline 1 continued: engine -> user-selected virtual mic target,
    // and/or -> the monitor path started above. These two downstream
    // producers are independent of each other by construction (separate
    // ring buffer pairs). Unlike before, the mic pipeline thread is now
    // *always* spawned (see `spawn_mic_pipeline` below) regardless of
    // whether either downstream role is configured yet, so that selecting
    // one for the first time via the GUI (a live switch, not just a
    // next-launch preference) has a running thread to reconnect to. ---
    let (virtual_mic_render, mic_out_p) = match virtual_mic_target_id {
        Some(id) if is_driver_render(id) => {
            crate::log_info!("[device] cleaned voice goes to ClearSpeak Microphone through the driver (not played into ClearSpeak Speaker)");
            (None, None)
        }
        Some(id) => {
            let (p, c) = make_ring_buffer(2.0);
            match HardwareRender::start_on_device_id(id, c, handles.counters.clone()) {
                Ok(render) => (Some(render), Some(p)),
                Err(e) => {
                    warnings.push(format!(
                        "Failed to start render into the selected virtual-mic-target device ({e:#}); \
                         the processed mic pipeline will keep running for the monitor path (if \
                         configured), but nothing is being forwarded to a virtual mic."
                    ));
                    (None, None)
                }
            }
        },
        None => {
            warnings.push(
                "No virtual mic target device selected - the processed mic signal is not being \
                 forwarded to a virtual microphone. Install a virtual audio cable and select its \
                 render endpoint in the GUI (see docs/VIRTUAL_DEVICES.md), or use the Monitor \
                 toggle to hear the processed signal directly without one."
                    .to_string(),
            );
            (None, None)
        }
    };

    let mic_in_swap = swap_consumer(Some(mic_in_c));
    let mic_out_swap = swap_producer(mic_out_p);
    let monitor_out_swap = swap_producer(monitor_out_p);

    // --- Driver-transport (see docs/DRIVER_PLAN.md): writes the mic
    // pipeline's final processed frame into a named shared-memory section,
    // ready for a future ClearSpeak virtual audio driver to read - see
    // `driver_transport`'s crate docs for the exact wire format. No reader
    // exists yet (no driver has been built), so this is a one-sided write
    // for now; failure to create the section is non-fatal (same graceful-
    // degradation pattern as a missing virtual-mic-target device above) -
    // the mic pipeline must keep running with or without this. ---
    let driver_writer = match driver_transport::SharedRingWriter::create(
        driver_transport::MIC_OUTPUT_SECTION_NAME,
        driver_transport::DEFAULT_CAPACITY_FRAMES,
        FRAME_SAMPLES as u32,
    ) {
        Ok(writer) => Some(writer),
        Err(e) => {
            warnings.push(format!(
                "Driver-transport shared section could not be created ({e:#}); no effect on \
                 normal operation (no driver reads it yet - see docs/DRIVER_PLAN.md)."
            ));
            None
        }
    };

    // ClearSpeak virtual microphone driver (separate project, see driver_pipe.rs): forwards the final frame to the
    // driver so apps can pick "ClearSpeak Microphone". No driver installed just means the frames are dropped.
    let driver_pipe = Some(crate::driver_pipe::DriverSink::start());

    // Echo reference: the speaker pipeline copies every frame it plays into this ring, and the mic pipeline's
    // echo canceller subtracts what that audio does to the mic. A plain ring (not swappable): both ends live
    // for the life of the process and either side just idles when the other has nothing.
    let (echo_ref_p, echo_ref_c) = make_ring_buffer(1.0);

    spawn_mic_pipeline(
        mic_in_swap.clone(),
        mic_out_swap.clone(),
        monitor_out_swap.clone(),
        handles.clone(),
        mic_voice_gate_stage,
        mic_noise_stage,
        mic_bvc_stage,
        accent_stage,
        transcript_stage,
        gender_stage,
        mic_studio_stage,
        driver_writer,
        driver_pipe,
        echo_ref_c,
        recorder_agent_tap,
    )?;

    // --- Pipeline 2 (speaker outbound): capture from a second, independent
    // virtual-cable instance's capture endpoint (what a call app's output
    // gets redirected into) -> Noise/BVC/Studio -> real physical speakers/
    // headphones. Independent thread, independent failure mode from
    // Pipeline 1 - a speaker-pipeline construction failure must not take
    // down the mic path (see `spawn_speaker_pipeline`'s docs). Unlike the
    // two virtual-cable ids, `real_speaker_output_id` treats `None` as
    // "system default output device", not "disabled" - there's always a
    // sensible real device to render into.
    let (speaker_capture, speaker_in_p) = match virtual_speaker_source_id {
        Some(id) => {
            let (p, c) = make_ring_buffer(2.0);
            match SpeakerSource::start(id, p, handles.speaker_counters.clone()) {
                Ok(capture) => (Some(capture), Some(c)),
                Err(e) => {
                    warnings.push(format!(
                        "Failed to start capture from the selected speaker-source device ({e:#}); \
                         incoming-call audio cleanup is unavailable until a working device is selected."
                    ));
                    (None, None)
                }
            }
        }
        None => {
            warnings.push(
                "No speaker-source device selected - Incoming call audio is not being captured for cleanup. Choose a second, \
                 independent virtual audio cable in Devices."
                    .to_string(),
            );
            (None, None)
        }
    };
    let (speaker_render, speaker_out_c) = if speaker_in_p.is_none() {
        // Like the monitor: no render until a speaker source is selected.
        (None, None)
    } else {
        let (p, c) = make_ring_buffer(2.0);
        let started = match real_speaker_output(real_speaker_output_id.map(str::to_string)) {
            Some(id) => HardwareRender::start_on_device_id(&id, c, handles.speaker_counters.clone()),
            None => HardwareRender::start_default(c, handles.speaker_counters.clone()),
        };
        match started {
            Ok(render) => (Some(render), Some(p)),
            Err(e) => {
                warnings.push(format!(
                    "Failed to start the real speaker/headphone output device ({e:#}); incoming-call \
                     audio cleanup has nowhere to render to."
                ));
                (None, None)
            }
        }
    };

    let speaker_in_swap = swap_consumer(speaker_in_p);
    let speaker_out_swap = swap_producer(speaker_out_c);

    spawn_speaker_pipeline(
        speaker_in_swap.clone(),
        speaker_out_swap.clone(),
        handles.clone(),
        speaker_noise_stage,
        speaker_bvc_stage,
        speaker_studio_stage,
        caller_transcript_stage,
        echo_ref_p,
        recorder_caller_tap,
    )?;

    handles.device_switcher = Arc::new(LiveAudioSwitcher {
        physical_mic: Mutex::new(mic_capture),
        virtual_mic_render: Mutex::new(virtual_mic_render),
        monitor_render: Mutex::new(monitor_render),
        speaker_capture: Mutex::new(speaker_capture),
        speaker_render: Mutex::new(speaker_render),
        real_speaker_output_id: Mutex::new(real_speaker_output_id.map(str::to_string)),
        app_capture: Mutex::new(None),
        caller_from_app: handles.caller_from_app.clone(),
        app_capture_failed: std::sync::atomic::AtomicU32::new(0),
        phone_caller: std::sync::atomic::AtomicBool::new(false),
        speaker_source_id: Mutex::new(virtual_speaker_source_id.map(str::to_string)),
        mic_in_swap,
        mic_out_swap,
        monitor_out_swap,
        speaker_in_swap,
        speaker_out_swap,
        counters: handles.counters.clone(),
        speaker_counters: handles.speaker_counters.clone(),
    });

    handles.warnings = std::sync::Arc::new(warnings);

    crate::log_info!("[startup] audio engine (models + devices + threads) ready in {} ms", engine_started.elapsed().as_millis());
    Ok(BootstrapOutcome {
        handles,
        devices: devices_list,
    })
}

/// Blocks (short-sleeping between polls - this is a plain consumer thread,
/// not the realtime WASAPI callback itself, so sleeping here is fine) until
/// `out` is fully filled from `consumer`.
///
/// Unlike the pre-live-switching version of this function, this never gives
/// up and returns `false`: `consumer` is a `SwapConsumer`, and its current
/// `None` state (no device configured for this role yet, or momentarily
/// mid-switch) is an ordinary, expected, *temporary* condition now - not a
/// sign the producer is gone forever - so the pipeline thread must keep
/// waiting rather than exit. A device permanently going away without a
/// replacement (e.g. unplugged) looks the same from here: silent underrun
/// forever, not a crash, matching this project's "never emit garbage,
/// silence on underrun" rule elsewhere.
/// How much buffered backlog to tolerate in `mic_in` before trimming it back
/// down - deliberately several frame periods (~40ms) above the nominal
/// single-frame 10ms budget, so ordinary scheduling jitter alone never
/// triggers a trim, but far short of `make_ring_buffer`'s full 2-second
/// capacity, which otherwise lets backlog grow unbounded.
///
/// Was 40 ms: a single 50 ms watchdog stall or a busy moment (accent conversion, Bluetooth catching up) cut real speech
/// before it reached Accent. Now only a lag above 150 ms is trimmed, back down to 40 ms.
const MAX_TOLERATED_BACKLOG_SAMPLES: usize = FRAME_SAMPLES * 15;
const BACKLOG_TARGET_SAMPLES: usize = FRAME_SAMPLES * 4;

/// Clock-drift correction: the capture device (physical mic) and the
/// eventual render device downstream of this pipeline (virtual cable) run on
/// two independent hardware/driver clocks, which are never perfectly
/// matched. Left unchecked, any tiny rate mismatch between them accumulates
/// in `mic_in`'s ring buffer over the length of a whole conversation -
/// `pull_frame_blocking` drains strictly FIFO and has no notion of "too
/// old," so nothing here previously stopped it from ever queuing samples all
/// the way up to the full 2-second buffer capacity, which is exactly the
/// "delay that grows the longer I talk" symptom observed live. Trimming the
/// backlog back down to a small bounded target every time it grows past that
/// keeps end-to-end latency roughly constant instead of monotonically
/// growing, at the cost of a few dropped (skipped) samples whenever a trim
/// actually fires - inaudible compared to a multi-second delay.
/// Returns how many samples were dropped (0 almost always).
fn trim_backlog(consumer: &SwapConsumer, counters: &dsp_core::FrameCounters) -> usize {
    let mut guard = consumer.lock().unwrap();
    let Some(c) = guard.as_mut() else { return 0 };
    let backlog = c.slots();
    if backlog <= MAX_TOLERATED_BACKLOG_SAMPLES {
        return 0;
    }
    let to_drop = backlog - BACKLOG_TARGET_SAMPLES;
    let mut dropped = 0usize;
    for _ in 0..to_drop {
        if c.pop().is_err() {
            break;
        }
        dropped += 1;
    }
    if dropped > 0 {
        counters.dropped_frames.fetch_add(1, Ordering::Relaxed);
        crate::log_error!(
            "[clearspeakrt] mic input backlog exceeded {MAX_TOLERATED_BACKLOG_SAMPLES} samples \
             (processing fell behind real time: the PC was busy, or the headset dropped out and caught up); \
             trimmed {dropped} samples to keep latency bounded"
        );
    }
    dropped
}

/// Fills `out` with the next frame; returns how many samples the backlog trim dropped first.
fn pull_frame_blocking(consumer: &SwapConsumer, out: &mut [f32], counters: &dsp_core::FrameCounters) -> usize {
    let trimmed = trim_backlog(consumer, counters);

    let mut n = 0;
    while n < out.len() {
        let popped = {
            let mut guard = consumer.lock().unwrap();
            guard.as_mut().and_then(|c| c.pop().ok())
        };
        match popped {
            Some(sample) => {
                out[n] = sample;
                n += 1;
            }
            None => thread::sleep(std::time::Duration::from_micros(200)),
        }
    }
    trimmed
}

/// Pushes `frame` into `producer`. A `None` swap (no device configured for
/// this role) silently discards the frame - there is nowhere for it to go,
/// which is the expected steady state before a device is ever selected for
/// this role, not an error.
fn push_frame(producer: &SwapProducer, frame: &[f32]) {
    let mut guard = producer.lock().unwrap();
    let Some(p) = guard.as_mut() else { return };
    push_frame_to_fixed(p, frame);
}

/// Same as `push_frame` but for a plain (non-swappable) `Producer<f32>` -
/// used for the speaker path's fixed hardware render output, which is not
/// one of the four live-switchable device-picker roles.
fn push_frame_to_fixed(producer: &mut Producer<f32>, frame: &[f32]) {
    for &sample in frame {
        if producer.push(sample).is_err() {
            // Downstream (render thread) isn't keeping up; drop the rest of
            // this frame rather than block the processing thread.
            crate::log_error!("[clearspeakrt] output ring buffer full, dropping frame");
            return;
        }
    }
}

/// Pipeline 1: mic capture -> Echo removal -> Noise -> BVC -> Studio -> virtual mic render.
/// Runs on its own thread for the life of the process.
///
/// Returns `Err` if the OS itself refuses to create the thread (e.g. thread-
/// handle exhaustion after many rapid device switches). This is the one
/// thread-spawn in the whole engine that used to `.expect()` on that
/// outcome - with `panic = "abort"` set in the release profile, a bare
/// `.expect()` here would take the *entire process* down instantly and
/// silently, unlike every other spawn in this codebase (WASAPI worker
/// threads, `WatchdogStage`'s worker), which already surface a `Result`
/// instead.
#[allow(clippy::too_many_arguments)]
fn spawn_mic_pipeline(
    mic_in: SwapConsumer,
    mic_out: SwapProducer,
    monitor_out: SwapProducer,
    handles: EngineHandles,
    mut voice_gate_stage: Box<dyn Stage>,
    mut noise_stage: Box<dyn Stage>,
    mut bvc_stage: Box<dyn Stage>,
    mut accent_stage: accent_onnx::pipeline::AccentStage,
    mut transcript_stage: asr_onnx::pipeline::TranscriptStage,
    mut gender_stage: gender::pipeline::GenderStage,
    mut studio_stage: Box<dyn Stage>,
    driver_writer: Option<driver_transport::SharedRingWriter>,
    mut driver_pipe: Option<crate::driver_pipe::DriverSink>,
    mut echo_ref: dsp_core::Consumer<f32>,
    mut recorder_tap: crate::call_recorder::RecorderTap,
) -> Result<()> {
    thread::Builder::new()
        .name("clearspeak-mic-pipeline".into())
        .spawn(move || {
            // Best-effort: see `audio_io::mmcss` - this thread runs the
            // Noise/BVC/Studio chain every 10ms and is exactly the kind of
            // realtime work MMCSS's "Pro Audio" category exists for.
            // Failure is silent and harmless (stays at normal priority).
            let _mmcss_guard = audio_io::mmcss::elevate_current_thread();
            let mut frame = vec![0.0f32; FRAME_SAMPLES];
            let silence = vec![0.0f32; FRAME_SAMPLES];
            let mut last_studio_preset = handles.mic_studio_preset.load();
            // Always-on, not a user toggle: corrects for quiet mic input
            // before it ever reaches RNNoise/BVC - see `dsp_core::AutoGainStage`
            // docs for the real, confirmed finding motivating this (RNNoise
            // suppressed voice alongside noise when input level was low;
            // this removes the dependency on the user having set Windows'
            // mic gain correctly).
            let mut auto_gain = dsp_core::AutoGainStage::new();
            // Mic boost: a fixed gain applied BEFORE noise cleanup, so Hush gets a healthy level instead of a quiet
            // Bluetooth call-mode voice it partly cuts (a boost after Hush could not bring that speech back). A
            // constant gain lifts voice and background equally, so the contrast Hush relies on is kept. Set by the
            // user (switch + slider, 0..+24 dB; off = 0). Soft knee at 0.8 (no clipping into Hush), ramped per frame,
            // exactly untouched at 0 dB.
            let mut mic_boost = dsp_core::PreGainStage::new();
            // Last stage: soft-limits loud bursts instead of letting them hard-clip. Untouched below 0.9.
            let mut output_limiter = dsp_core::OutputLimiter::new();
            // Clock-drift compensation before the fan-out (see `dsp_core::DriftCompensator`).
            let mut drift = dsp_core::DriftCompensator::new();
            let mut synced = vec![0.0f32; FRAME_SAMPLES];
            let sync_clock = Instant::now();
            let mut last_sync_log = Instant::now();
            let mut last_accent_gaps = 0u32;
            let mut health = crate::diag::PathHealth::default();
            let mut echo_canceller = aec::NlmsAec::new_default();
            let mut echo_reference = vec![0.0f32; FRAME_SAMPLES];
            // Frames left in which call audio counts as playing (1 s after the last reference frame).
            let mut reference_recent = 0u32;
            loop {
                let trimmed = pull_frame_blocking(&mic_in, &mut frame, &handles.counters);
                if trimmed > 0 {
                    // Dropped on purpose to cut the delay: drift correction must not stretch the voice to put it back.
                    drift.skip(trimmed);
                    // The call recording fills the same length with silence, so its two sides stay in step.
                    recorder_tap.gap(trimmed);
                }
                let started = Instant::now();
                // Echo removal runs first, on the raw mic, where the echo is still a linear copy of the call
                // audio. The reference ring is always drained (even when off) so it never goes stale: keep
                // at most ~30 ms of backlog, and use silence when no full frame of call audio is waiting.
                // Trimmed in whole frames, only when over 30 ms: dropping single samples every frame shifted the
                // reference against the echo by a different amount each time, and the filter had to keep re-learning.
                while echo_ref.slots() > FRAME_SAMPLES * 3 {
                    for _ in 0..FRAME_SAMPLES {
                        let _ = echo_ref.pop();
                    }
                }
                let have_reference = echo_ref.slots() >= FRAME_SAMPLES;
                if have_reference {
                    for r in echo_reference.iter_mut() {
                        *r = echo_ref.pop().unwrap_or(0.0);
                    }
                    reference_recent = 100;
                } else {
                    echo_reference.fill(0.0);
                    reference_recent = reference_recent.saturating_sub(1);
                }
                // While call audio is playing, a frame with no reference ready still runs (with silence), so the
                // filter's history keeps moving in step with the echo instead of skipping a frame.
                if handles.echo_cancel.is_on() && reference_recent > 0 {
                    aec::AecEngine::process(&mut echo_canceller, &mut frame, &echo_reference);
                }
                // "Before" meter: raw mic peak, same plain peak-store as `handles.level` below (which is the
                // post-chain "After" peak).
                let in_peak = frame.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
                handles.input_level.store(in_peak);

                // Deliberate, narrow exception to "no allocation in the
                // realtime hot path": a preset change is a rare, deliberate
                // user action (not per-frame data), so once per frame we
                // cheaply load the shared atomic and only on an actual
                // change do we allocate a fresh `StudioStage` and swap it
                // into this thread-local variable. The common case (no
                // change) is a single relaxed atomic load, same cost as any
                // other toggle check in this loop.
                let current_preset = handles.mic_studio_preset.load();
                if current_preset != last_studio_preset {
                    studio_stage = Box::new(studio_dsp::StudioStage::new(
                        crate::shared::studio_preset_from_index(current_preset),
                    ));
                    last_studio_preset = current_preset;
                }

                // Must run BEFORE auto_gain - see `dsp_core::VoiceGateStage`'s
                // docs and `mic_voice_gate_stage`'s construction comment above.
                run_if_enabled(voice_gate_stage.as_mut(), &handles.mic_voice_gate, &mut frame);

                mic_boost.set_db(handles.mic_boost.load().min(dsp_core::MIC_BOOST_MAX_DB) as f32);
                // Before Hush/BVC (and before RNNoise/AutoGain on the BVC-off path).
                mic_boost.process(&mut frame);

                // Real finding: when BVC (Hush/DeepFilterNet/etc, whichever
                // the router has selected) is on, running AutoGain and
                // RNNoise ahead of it was actively counterproductive -
                // AutoGain boosted quiet background voices (e.g. a
                // neighbour talking during the user's own silent pauses)
                // up toward the target level BEFORE BVC ever saw them,
                // undoing exactly the contrast BVC needs to tell "target
                // speaker" from "background" apart; and RNNoise had
                // already reshaped the signal (its own denoising) before
                // handing it to a backend that does its own denoising
                // internally, double-processing audio that was never
                // trained for that. So: when BVC is on, it runs FIRST,
                // directly on the raw post-voice-gate mic signal, RNNoise
                // is skipped entirely (BVC already suppresses noise), and
                // AutoGain runs AFTER BVC instead of before it. When BVC is
                // off, the original order (AutoGain -> RNNoise -> BVC
                // no-op) is unchanged.
                // Low-end PC mode (`perf_governor`): stages paused while the PC cannot keep up. The user's
                // switches are untouched; this only skips work.
                let perf = handles.perf_step.load();
                let light = crate::perf_governor::light_mic_noise(perf);
                // A busy PC holds the speech model back but the transcript still gets every frame (copying is
                // cheap), so nothing said meanwhile is lost; it catches up later.
                transcript_stage.set_busy(crate::perf_governor::skip_transcript(perf));
                if handles.mic_bvc.is_on() && !light {
                    bvc_stage.process(&mut frame);
                    transcript_stage.process(&mut frame); // tap only: what you said, after BVC cleanup
                    // Tap only: the cleaned voice, for the Accent voice "Auto" (off = one atomic load).
                    gender_stage.process(&mut frame);
                    // Accent conversion sits right after BVC (which does the cleanup) and before AutoGain.
                    // Off = one atomic load, frame untouched. It is its own switch, independent of BVC.
                    accent_stage.process(&mut frame);
                    auto_gain.process(&mut frame);
                } else {
                    // BVC off: Accent (if switched on) gets the post-voice-gate mic signal - never the
                    // RNNoise output, which runs after it. Cleaner input = better conversion, so BVC on is
                    // still recommended.
                    // Tap before Accent (it must hear what you said, not the converted voice), so it gets no
                    // RNNoise, which runs after Accent; ASR models are trained on noisy speech anyway.
                    transcript_stage.process(&mut frame);
                    gender_stage.process(&mut frame);
                    accent_stage.process(&mut frame);
                    auto_gain.process(&mut frame);
                    if light && handles.mic_bvc.is_on() {
                        // Background-voice removal paused to save CPU: the light noise removal stands in.
                        noise_stage.process(&mut frame);
                    } else {
                        run_if_enabled(noise_stage.as_mut(), &handles.mic_noise, &mut frame);
                    }
                    // `handles.mic_bvc` is already known false here, so this
                    // is a no-op - kept as `run_if_enabled` (rather than
                    // skipped outright) only so a live toggle flip between
                    // this check and the next frame can't leave BVC
                    // permanently unrun; see `run_if_enabled`'s docs.
                    run_if_enabled(bvc_stage.as_mut(), &handles.mic_bvc, &mut frame);
                }
                if !crate::perf_governor::skip_studio(perf) {
                    run_if_enabled(studio_stage.as_mut(), &handles.mic_studio, &mut frame);
                }
                output_limiter.process(&mut frame);

                let peak = frame.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
                handles.level.store(peak);

                let elapsed_ns = started.elapsed().as_nanos() as u64;
                handles.latency_log.record_ns(elapsed_ns);
                handles.counters.frames_processed.fetch_add(1, Ordering::Relaxed);
                if elapsed_ns > DEADLINE_NS {
                    handles.counters.deadline_misses.fetch_add(1, Ordering::Relaxed);
                }
                health.frame(elapsed_ns, in_peak, peak);

                // Master mute: unlike the individual Noise/BVC/Studio
                // toggles above (which only skip their OWN stage, leaving
                // the frame passing through untouched when off), this
                // genuinely silences the frame before it goes anywhere -
                // real gap this closes: turning every individual stage off
                // still forwarded raw, unprocessed mic audio, which a user
                // hit live ("everything is off, I can still hear audio").
                // Applied after metering (so the level meter still reflects
                // real mic activity while muted) but before every fan-out
                // below.
                if !handles.mic_master_enabled.is_on() {
                    frame.copy_from_slice(&silence);
                }
                // Call recording, agent side: exactly what goes out to the call (copy only; off = one atomic load).
                recorder_tap.push(&frame);

                // Keep the outputs in step with real time: a slow or gappy mic clock (Bluetooth call mode) is
                // stretched by up to 1 % instead of letting the driver/cable buffers run dry into silence (cut
                // words). Bit-exact pass-through while the mic keeps time; usually one frame out per frame in.
                drift.push(&frame, started.duration_since(sync_clock).as_secs_f64());
                if last_sync_log.elapsed() >= std::time::Duration::from_secs(60) {
                    last_sync_log = Instant::now();
                    let s = drift.take_stats();
                    let accent = handles.accent.status();
                    let gaps = accent.underruns;
                    crate::log_info!(
                        "[health] mic last 60s: {}",
                        health.take_line(crate::shared::counters_to_array(&handles.counters))
                    );
                    crate::log_info!(
                        "[health] mic settings: boost +{} dB, hush {}, accent {}",
                        handles.mic_boost.load(),
                        match handles.mic_hush_status.as_ref() {
                            Some(st) if st.is_bypassed() => "BYPASSED (stalled)",
                            Some(_) => "running",
                            None => "not loaded",
                        },
                        if accent.state == accent_onnx::pipeline::AccentState::Off {
                            "off".to_string()
                        } else {
                            format!("{} (speed {:.2}, cushion {} ms, gaps +{})", accent.line(), accent.rtf, accent.jitter_ms, gaps.saturating_sub(last_accent_gaps))
                        }
                    );
                    crate::log_info!(
                        "[clearspeakrt] mic sync last 60s: ratio {:.4}..{:.4}, behind {:.1} ms, {} restart(s); accent gaps +{}",
                        s.min_ratio,
                        s.max_ratio,
                        s.deficit_ms,
                        s.resets,
                        gaps.saturating_sub(last_accent_gaps)
                    );
                    last_accent_gaps = gaps;
                }
                while drift.pop_frame(&mut synced) {
                // Hand a *copy* of the one final processed frame to each
                // independent downstream path that's actually active. This
                // is the fan-out `dsp_core`'s SPSC ring buffers can't do on
                // their own (one producer, one consumer per ring buffer,
                // per `RingBuffer::new`'s docs) - each path got its own
                // ring buffer pair back in `engine::start`, and here we just
                // push the same samples into whichever of the (up to two)
                // producers exist.
                // Virtual microphone switched off (Devices page): meeting apps get silence. The monitor below
                // still plays the processed voice, so the user can test without being heard in a call.
                let to_meeting: &[f32] = if handles.virtual_mic.is_on() { &synced } else { &silence };
                // The built-in phone gets the same final voice (noise removed, accent converted); a no-op without a
                // live phone call.
                sip_phone::feed_mic(&synced);
                push_frame(&mic_out, to_meeting);
                // Real, tested write into the driver-transport shared
                // section (see docs/DRIVER_PLAN.md) - a genuine second
                // consumer of the same final processed frame, exactly like
                // `mic_out`/`monitor_out` above. `push_frame` never blocks
                // (drops + counts on a full ring), matching every other
                // sink on this thread; `None` (section creation failed at
                // startup) is a silent no-op, same graceful-degradation
                // pattern as `mic_out`'s own `None` case.
                if let Some(writer) = driver_writer.as_ref() {
                    writer.push_frame(to_meeting);
                }
                // Same frame to the ClearSpeak driver's microphone (queued; a sender thread does the system call).
                if let Some(pipe) = driver_pipe.as_mut() {
                    pipe.push_frame(to_meeting);
                }
                // When the Monitor toggle is off, push real silence instead
                // of skipping the push entirely, so the monitor render
                // thread doesn't starve/underrun-log just because the user
                // wants it muted rather than torn down. If no monitor device
                // is configured at all, `push_frame` on a `None` swap is
                // already a no-op either way.
                if handles.monitor.is_on() {
                    push_frame(&monitor_out, &synced);
                } else {
                    push_frame(&monitor_out, &silence);
                }
                }
            }
        })
        .context("spawning mic pipeline thread")?;
    Ok(())
}

/// Pipeline 2: speaker-source capture (a second, independent virtual-cable
/// instance's capture endpoint) -> Noise -> BVC (Off/Hush/DeepFilterNet
/// only, see `tse_engine::SpeakerBvcRouterStage`) -> Studio -> real
/// physical speaker/headphone render. Runs on its own dedicated thread for
/// the life of the process, entirely independent of `spawn_mic_pipeline` -
/// a construction failure or a slow/wedged stage here never blocks or takes
/// down the mic path (each BVC stage is already individually wrapped in its
/// own `WatchdogStage` before reaching this function, same as the mic
/// path).
///
/// Deliberately simpler than `spawn_mic_pipeline`: no Voice Gate (that
/// stage's asymmetric-attack/release "who's the loud one" logic was built
/// for suppressing a quieter background voice behind the MIC's speaker -
/// there is no natural "who is louder" contrast to key off of for an
/// arbitrary incoming call), no AutoGain (incoming call audio is
/// whatever level the remote party/call app already normalized it to - not
/// this project's mic-input-gain problem to fix), no driver-transport
/// write, and no second "monitor" fan-out (exactly one
/// render target, the real speaker output).
/// Adds one played frame to the exposure meter, using the ear offset the tick thread keeps up to date.
fn exposure_meter_frame(
    handles: &EngineHandles,
    meter: &mut dsp_core::ExposureMeter,
    frame: &[f32],
    second_energy: &mut f64,
    second_frames: &mut u32,
) {
    let offset = handles.exposure.ear_offset_db.load();
    meter.add_frame(frame, (!offset.is_nan()).then_some(offset));
    let l = meter.last_level_db();
    if l > 0.0 {
        *second_energy += 10f64.powf(l as f64 / 10.0);
    }
    *second_frames += 1;
}

/// Once a second: take any totals the tick thread asked to start from, publish the totals and the levels.
/// Only `try_lock`, so the audio thread never waits.
fn exposure_publish(
    handles: &EngineHandles,
    meter: &mut dsp_core::ExposureMeter,
    second_energy: &mut f64,
    second_frames: &mut u32,
) {
    let ex = &handles.exposure;
    if let Ok(mut r) = ex.replace.try_lock() {
        if let Some(t) = r.take() {
            meter.set_totals(t);
        }
    }
    let now_db = if *second_frames > 0 && *second_energy > 0.0 {
        10.0 * (*second_energy / *second_frames as f64).log10()
    } else {
        0.0
    };
    (*second_energy, *second_frames) = (0.0, 0);
    ex.now_db.store(now_db as f32);
    if now_db > 0.0 {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        ex.last_heard.store(secs, Ordering::Relaxed);
    }
    let t = meter.totals();
    ex.dose_pct.store((t.dose * 100.0) as f32);
    ex.avg_db.store(t.avg_db() as f32);
    if let Ok(mut slot) = ex.totals.try_lock() {
        *slot = t;
    }
}

fn spawn_speaker_pipeline(
    speaker_in: SwapConsumer,
    speaker_out: SwapProducer,
    handles: EngineHandles,
    mut noise_stage: Box<dyn Stage>,
    mut bvc_stage: Box<dyn Stage>,
    mut studio_stage: Box<dyn Stage>,
    mut caller_transcript: asr_onnx::pipeline::TranscriptStage,
    mut echo_ref: Producer<f32>,
    mut recorder_tap: crate::call_recorder::RecorderTap,
) -> Result<()> {
    thread::Builder::new()
        .name("clearspeak-speaker-pipeline".into())
        .spawn(move || {
            let _mmcss_guard = audio_io::mmcss::elevate_current_thread();
            let mut frame = vec![0.0f32; FRAME_SAMPLES];
            let silence = vec![0.0f32; FRAME_SAMPLES];
            let mut last_studio_preset = handles.speaker_studio_preset.load();
            let mut health = crate::diag::PathHealth::default();
            let mut last_health_log = Instant::now();
            // Hearing protection: shock guard + final ceiling, then the exposure meter on exactly what is played.
            let mut shock = dsp_core::ShockGuard::new();
            let mut ceiling = dsp_core::OutputLimiter::new();
            let mut shocks_seen = 0u64;
            let mut exposure = dsp_core::ExposureMeter::new();
            let mut exposure_frames = 0u32;
            let (mut second_energy, mut second_frames) = (0.0f64, 0u32);
            // Clock-drift compensation, as on the mic path: the call source (a cable, or the ClearSpeak driver) and
            // the headset run on different clocks, so without it the headset buffer slowly runs dry (gaps) or fills
            // up (growing delay) over a long call.
            let mut drift = dsp_core::DriftCompensator::new();
            let mut synced = vec![0.0f32; FRAME_SAMPLES];
            let sync_clock = Instant::now();
            // Each switch fades over one frame when it changes, so turning a feature on or off while the caller talks
            // (the agent, the admin's rules, or the CPU saver) does not click.
            let (mut sw_noise, mut sw_bvc, mut sw_studio, mut sw_shock) =
                (dsp_core::SmoothSwitch::new(), dsp_core::SmoothSwitch::new(), dsp_core::SmoothSwitch::new(), dsp_core::SmoothSwitch::new());
            loop {
                let trimmed = pull_frame_blocking(&speaker_in, &mut frame, &handles.speaker_counters);
                if trimmed > 0 {
                    // Dropped on purpose to cut the delay: drift correction must not stretch it back in.
                    drift.skip(trimmed);
                    recorder_tap.gap(trimmed);
                }
                let started = Instant::now();
                // Caller copied from the call app itself (no cable or driver): the agent already hears the call app
                // directly, so this copy is only recorded and transcribed - no cleanup, nothing played, no echo
                // reference. Costs next to nothing.
                if handles.caller_from_app.load(Ordering::Relaxed) != 0 {
                    caller_transcript.process(&mut frame);
                    recorder_tap.push(&frame);
                    handles.speaker_counters.frames_processed.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let in_peak = frame.iter().fold(0.0f32, |m, &s| m.max(s.abs()));

                let current_preset = handles.speaker_studio_preset.load();
                if current_preset != last_studio_preset {
                    studio_stage = Box::new(studio_dsp::StudioStage::new(
                        crate::shared::studio_preset_from_index(current_preset),
                    ));
                    last_studio_preset = current_preset;
                }

                let perf = handles.perf_step.load();
                let bvc_on = handles.speaker_bvc.is_on() && !crate::perf_governor::skip_speaker_bvc(perf);
                // DeepFilterNet removes the noise itself: RNNoise before it as well made the caller about 6 dB quieter
                // and less clear (measured: app/src/speaker_check.rs). Noise removal waits while it runs.
                let deep_filter = bvc_on && handles.speaker_bvc_backend.load() == tse_engine::SpeakerBvcBackend::DeepFilter.to_index();
                sw_noise.run(handles.speaker_noise.is_on() && !deep_filter, &mut frame, |f| noise_stage.process(f));
                sw_bvc.run(bvc_on, &mut frame, |f| bvc_stage.process(f));
                // Tap only: the caller's words for the transcript, after cleanup and before the tone shaping.
                caller_transcript.process(&mut frame);
                let studio_on = handles.speaker_studio.is_on() && !crate::perf_governor::skip_studio(perf);
                sw_studio.run(studio_on, &mut frame, |f| studio_stage.process(f));
                let guard_on = handles.speaker_shock_guard.is_on();
                sw_shock.run(guard_on, &mut frame, |f| {
                    shock.process(f);
                    ceiling.process(f);
                });
                if guard_on {
                    let ev = shock.events();
                    if ev > shocks_seen {
                        handles.exposure.shocks.fetch_add(ev - shocks_seen, Ordering::Relaxed);
                        shocks_seen = ev;
                        crate::log_info!(
                            "[shock] loud sound on the call audio blocked (input peak {:.1} dBFS)",
                            20.0 * in_peak.max(1e-6).log10()
                        );
                    }
                }
                // Call recording, caller side: what the agent hears (copy only; off = one atomic load).
                recorder_tap.push(&frame);
                if handles.speaker_master_enabled.is_on() {
                    exposure_meter_frame(&handles, &mut exposure, &frame, &mut second_energy, &mut second_frames);
                }
                exposure_frames += 1;
                if exposure_frames >= 100 {
                    exposure_frames = 0;
                    exposure_publish(&handles, &mut exposure, &mut second_energy, &mut second_frames);
                }

                let elapsed_ns = started.elapsed().as_nanos() as u64;
                handles.speaker_latency_log.record_ns(elapsed_ns);
                handles.speaker_counters.frames_processed.fetch_add(1, Ordering::Relaxed);
                if elapsed_ns > DEADLINE_NS {
                    handles.speaker_counters.deadline_misses.fetch_add(1, Ordering::Relaxed);
                }
                health.frame(elapsed_ns, in_peak, frame.iter().fold(0.0f32, |m, &s| m.max(s.abs())));
                if last_health_log.elapsed() >= std::time::Duration::from_secs(60) {
                    last_health_log = Instant::now();
                    let (shock_events, deepest_cut) = shock.take_stats();
                    shocks_seen = 0;
                    let t = exposure.totals();
                    let sync = drift.take_stats();
                    crate::log_info!(
                        "[health] caller audio last 60s: {} | noise {}, voices {} ({}, strength {}), studio {} | \
                         sync ratio {:.4}..{:.4}, {} restart(s) | loud-sound protection {}: \
                         {shock_events} blocked, deepest cut {deepest_cut:.0} dB | exposure today {:.0}%, avg {:.0} dB \
                         over {:.0} min",
                        health.take_line(crate::shared::counters_to_array(&handles.speaker_counters)),
                        if handles.speaker_noise.is_on() { "on" } else { "off" },
                        if handles.speaker_bvc.is_on() { "on" } else { "off" },
                        crate::diag::speaker_bvc_backend_name(handles.speaker_bvc_backend.load()),
                        crate::ui_logic::nr_strength_name(handles.speaker_nr_strength.load()),
                        if handles.speaker_studio.is_on() { "on" } else { "off" },
                        sync.min_ratio,
                        sync.max_ratio,
                        sync.resets,
                        if handles.speaker_shock_guard.is_on() { "on" } else { "off" },
                        t.dose * 100.0,
                        t.avg_db(),
                        t.listen_secs / 60.0,
                    );
                }

                // Master mute - see `spawn_mic_pipeline`'s matching comment
                // for why this exists as a genuine silence, separate from
                // the individual Noise/BVC/Studio toggles above.
                let playing = handles.speaker_master_enabled.is_on();
                drift.push(if playing { &frame } else { &silence }, started.duration_since(sync_clock).as_secs_f64());
                while drift.pop_frame(&mut synced) {
                    push_frame(&speaker_out, &synced);
                    if playing {
                        // What the speakers are about to play, for the mic pipeline's echo canceller. Drop on full.
                        for &sample in &synced {
                            if echo_ref.push(sample).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        })
        .context("spawning speaker pipeline thread")?;
    Ok(())
}
