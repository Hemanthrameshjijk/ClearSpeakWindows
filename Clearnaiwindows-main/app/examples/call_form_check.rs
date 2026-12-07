//! Fills one call's CRM form with the real worker and the real form model, as the app does after a call.
//!
//!     set CALL_FORM_DIR=<folder with llama-server.exe and the .gguf>   (else form_model next to the exe / app data)
//!     cargo run --release -p clearspeak-app --example call_form_check -- <call>.jsonl [--interrupt]
//!
//! `--interrupt`: a "call" starts 8 s into the work and ends 10 s later; the form must still be filled after it.
//! Prints the form file and how long it took.
use std::path::Path;
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let file = args.iter().find(|a| !a.starts_with("--")).expect("usage: call_form_check <call>.jsonl [--interrupt]");
    let interrupt = args.iter().any(|a| a == "--interrupt");
    let stem = file.trim_end_matches(".jsonl");
    let form = clearspeak_app::call_form::form_path(Path::new(stem));
    let _ = std::fs::remove_file(&form);
    match clearspeak_app::call_form::find_model() {
        Some((exe, gguf)) => println!("model: {} with {}", gguf.display(), exe.display()),
        None => println!("no form model found: only the patterns will fill the form"),
    }
    let w = clearspeak_app::call_form::Worker::start();
    let t0 = Instant::now();
    w.queue(Path::new(stem));
    let mut interrupted = false;
    loop {
        std::thread::sleep(Duration::from_millis(500));
        if interrupt && !interrupted && t0.elapsed() > Duration::from_secs(8) {
            println!("[{:>5.1}s] a call starts", t0.elapsed().as_secs_f32());
            w.set_in_call(true);
            std::thread::sleep(Duration::from_secs(10));
            println!("[{:>5.1}s] the call ends", t0.elapsed().as_secs_f32());
            w.set_in_call(false);
            interrupted = true;
        }
        let status = clearspeak_app::call_form::status_of(&form).unwrap_or_default();
        if status != "pending" && !status.is_empty() {
            println!("[{:>5.1}s] status: {status}", t0.elapsed().as_secs_f32());
            break;
        }
        if t0.elapsed() > Duration::from_secs(900) {
            println!("gave up after 15 minutes");
            std::process::exit(1);
        }
    }
    println!("{}", std::fs::read_to_string(&form).unwrap_or_default());
}
