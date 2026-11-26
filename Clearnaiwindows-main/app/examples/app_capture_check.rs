//! Captures what ONE program plays (per-app capture, no cable) for a few seconds and writes it to a WAV, the same way
//! the engine captures the caller from eyeBeam when there is no second cable.
//!   cargo run --release -p clearspeak-app --example app_capture_check -- <pid | exe name, e.g. eyeBeam.exe> [secs] [out.wav]
//! Prints the level each second. Run it during a test call (or while the program plays any sound).

#[cfg(windows)]
fn main() {
    use std::time::{Duration, Instant};
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(target) = args.first() else {
        eprintln!("usage: app_capture_check <pid | exe name> [secs] [out.wav]");
        return;
    };
    let secs: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(10);
    let out = args.get(2).cloned().unwrap_or_else(|| "app_capture_check.wav".into());
    let pid = match target.parse::<u32>() {
        Ok(p) => p,
        Err(_) => match find_pid(target) {
            Some(p) => p,
            None => {
                eprintln!("no running process named {target}");
                return;
            }
        },
    };
    println!("capturing process {pid} for {secs} s -> {out}");
    let (producer, mut consumer) = dsp_core::make_ring_buffer(4.0);
    let counters = std::sync::Arc::new(dsp_core::FrameCounters::default());
    let tap = match audio_io::app_loopback::AppLoopbackTap::start(pid, producer, counters) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("could not start: {e:#}");
            return;
        }
    };
    let mut all = Vec::new();
    let t0 = Instant::now();
    let mut next = 1u64;
    while t0.elapsed() < Duration::from_secs(secs) {
        std::thread::sleep(Duration::from_millis(50));
        while let Ok(s) = consumer.pop() {
            all.push(s);
        }
        if t0.elapsed() >= Duration::from_secs(next) {
            let tail = &all[all.len().saturating_sub(48_000)..];
            let peak = tail.iter().fold(0.0f32, |m, s| m.max(s.abs()));
            println!("{next:>3} s: {} samples so far, last-second peak {:.1} dBFS{}", all.len(), 20.0 * peak.max(1e-9).log10(), if tap.is_finished() { " (capture stopped)" } else { "" });
            next += 1;
        }
    }
    tap.stop();
    let i16s: Vec<i16> = all.iter().map(|s| (s.clamp(-1.0, 1.0) * 32767.0) as i16).collect();
    match std::fs::write(&out, [clearspeak_app::wav::header(48_000, 1, i16s.len() as u32 * 2).as_slice(), bytemuck_i16(&i16s)].concat()) {
        Ok(()) => println!("wrote {out} ({:.1} s of sound captured)", all.len() as f32 / 48_000.0),
        Err(e) => eprintln!("could not write {out}: {e}"),
    }
}

#[cfg(windows)]
fn bytemuck_i16(v: &[i16]) -> &[u8] {
    // SAFETY: i16 has no padding; the slice covers exactly the same memory.
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2) }
}

#[cfg(windows)]
fn find_pid(name: &str) -> Option<u32> {
    let out = std::process::Command::new("tasklist").args(["/FI", &format!("IMAGENAME eq {name}"), "/FO", "CSV", "/NH"]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().find_map(|l| l.split(',').nth(1).and_then(|p| p.trim_matches('"').parse().ok()))
}

#[cfg(not(windows))]
fn main() {}
