//! End-to-end check that switching a person off on the Admin Server stops the PC, against a running server.
//!
//!   set ProgramData=C:\some\test\folder  and  set LOCALAPPDATA=C:\some\test\folder2  (the real ClearSpeak is untouched)
//!   cargo run -p clearspeak-app --example switch_off_e2e -- https://server CSE1-token <flag file>
//!
//! Enrols, runs the real heartbeat thread until it reports "connected", prints READY, then waits for <flag file>
//! (create it after switching the person off on the server) and checks that the PC signs itself out with the reason.

use std::time::{Duration, Instant};

use clearspeak_app::server_link::{self, conn, enrol, heartbeat};

fn wait(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    false
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (url, token, flag) = (args[1].clone(), args[2].clone(), std::path::PathBuf::from(&args[3]));
    let pd = std::path::PathBuf::from(std::env::var("ProgramData").expect("set ProgramData to a test folder"));
    std::fs::create_dir_all(pd.join("ClearSpeak")).unwrap();
    std::fs::write(pd.join("ClearSpeak").join("agent.json"), format!(r#"{{"server_url": "{url}", "enroll_token": "{token}"}}"#)).unwrap();

    clearspeak_app::device_id::start_reading();
    wait(30, || clearspeak_app::device_id::code().is_some());
    enrol::spawn_if_needed();
    let ok = wait(60, || clearspeak_app::online_license::load().activated());
    println!("1 enrol: {}", if ok { "OK" } else { "FAILED" });
    if !ok {
        std::process::exit(1);
    }
    heartbeat::spawn(Box::new(heartbeat::EngineState::default));
    let ok = wait(60, || conn::state() == conn::CONNECTED);
    println!("2 heartbeat: {} (window line: {:?})", if ok { "connected" } else { "FAILED" }, server_link::live().link);
    println!("READY");
    if !wait(300, || flag.exists()) {
        println!("no flag file: stopping");
        std::process::exit(1);
    }
    let off = wait(90, || !clearspeak_app::online_license::load().activated());
    let msgs = server_link::live().messages;
    println!("3 switched off: {} ; message shown: {:?} ; sign-out count {}", if off { "SIGNED OUT" } else { "STILL SIGNED IN (FAILED)" },
             msgs, server_link::live().sign_out_gen);
    std::process::exit(if off && !msgs.is_empty() { 0 } else { 1 });
}
