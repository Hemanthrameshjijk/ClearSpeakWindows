//! Per-app loopback: what ONE program (e.g. eyeBeam) plays, captured straight from Windows (Windows 10 2004 /
//! build 19041 and later, `ActivateAudioInterfaceAsync` with `PROCESS_LOOPBACK`). Used to record and transcribe the
//! caller with no second virtual cable and no driver: the softphone keeps playing to the real headset, and this is a
//! read-only copy of its sound.
//!
//! Differences from the endpoint loopback in `loopback.rs`:
//! - Windows only sends packets while the program is playing, so a quiet second is normal here, not a dead device:
//!   a wait timeout just loops.
//! - Most `IAudioClient` queries are not implemented on this kind of client (see the `wasapi` docs), so the buffer
//!   size check is skipped.
//! - When the program exits, reads fail; the thread then stops (`is_finished`) and the owner starts a new tap on the
//!   program's next process.

#![cfg(windows)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use dsp_core::{FrameCounters, Producer, FRAME_SAMPLES};
use wasapi::{initialize_mta, AudioClient, Direction, StreamMode};

use crate::bytes::pop_f32_le;
use crate::{engine_wave_format, REQUESTED_BUFFER_DURATION_HNS};

/// Failed opens/reads in a row before the tap gives up (the program has most likely exited).
const MAX_FAILURES: u32 = 5;

/// Owns the capture thread. Dropping it (or `stop`) ends the thread.
pub struct AppLoopbackTap {
    pid: u32,
    stop_flag: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl AppLoopbackTap {
    /// Starts capturing what process `pid` (and its child processes) plays, as 48 kHz mono f32 frames into
    /// `producer`.
    pub fn start(pid: u32, producer: Producer<f32>, counters: Arc<FrameCounters>) -> Result<Self> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let (thread_stop, thread_finished) = (stop_flag.clone(), finished.clone());
        let handle = thread::Builder::new()
            .name("audio-io-app-loopback".into())
            .spawn(move || {
                let mut producer = producer;
                let _mmcss_guard = crate::mmcss::elevate_current_thread();
                let mut failures = 0u32;
                while !thread_stop.load(Ordering::Relaxed) {
                    match app_loop(pid, &mut producer, &thread_stop, &counters) {
                        Ok(()) => break,
                        Err(e) => {
                            failures += 1;
                            crate::report_error(&format!("[audio-io] app capture (process {pid}) error {failures}/{MAX_FAILURES}: {e:#}"));
                            if failures >= MAX_FAILURES {
                                break;
                            }
                            crate::sleep_respecting_stop(Duration::from_secs(1), &thread_stop);
                        }
                    }
                }
                thread_finished.store(true, Ordering::Relaxed);
            })
            .context("spawning app capture thread")?;
        Ok(Self { pid, stop_flag, finished, handle: Some(handle) })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The thread has stopped by itself (the program exited or capture kept failing).
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Relaxed)
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for AppLoopbackTap {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn app_loop(pid: u32, producer: &mut Producer<f32>, stop_flag: &Arc<AtomicBool>, counters: &FrameCounters) -> Result<()> {
    let _ = initialize_mta();
    let mut client = AudioClient::new_application_loopback_client(pid, true).context("activating per-app loopback (needs Windows 10 2004 or later)")?;
    let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: REQUESTED_BUFFER_DURATION_HNS };
    client.initialize_client(&engine_wave_format(), &Direction::Capture, &mode).context("initializing per-app loopback client")?;
    let event = client.set_get_eventhandle().context("getting app capture event handle")?;
    let capture = client.get_audiocaptureclient().context("getting app capture client")?;
    client.start_stream().context("starting app capture stream")?;

    let mut bytes: VecDeque<u8> = VecDeque::with_capacity(FRAME_SAMPLES * 4 * 4);
    let mut pending: Vec<f32> = Vec::with_capacity(FRAME_SAMPLES);
    while !stop_flag.load(Ordering::Relaxed) {
        // Nothing playing = no packets and a timeout: normal for this kind of capture.
        if event.wait_for_event(500).is_err() {
            continue;
        }
        loop {
            match capture.get_next_packet_size().context("polling app capture packet size")? {
                Some(frames) if frames > 0 => {}
                _ => break,
            }
            capture.read_from_device_to_deque(&mut bytes).context("reading app capture audio")?;
            while let Some(sample) = pop_f32_le(&mut bytes) {
                pending.push(sample);
                if pending.len() == FRAME_SAMPLES {
                    for &s in &pending {
                        if producer.push(s).is_err() {
                            counters.input_overruns.fetch_add(1, Ordering::Relaxed);
                            counters.dropped_frames.fetch_add(1, Ordering::Relaxed);
                            break;
                        }
                    }
                    pending.clear();
                }
            }
        }
    }
    client.stop_stream().ok();
    Ok(())
}
