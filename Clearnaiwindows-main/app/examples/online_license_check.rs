//! Tries online activation and one check-in against a license server, outside the window.
//!
//!   set CLEARSPEAK_LICENSE_URL=https://license.example.com   (or http://127.0.0.1:8000 for a server on this PC)
//!   set LOCALAPPDATA=C:\some\test\folder                      (so the real ClearSpeak on this PC is not touched)
//!   cargo run -p clearspeak-app --example online_license_check -- ABCD-EFGH-JKLM
//!
//! Prints what the window and the engine would see. With no code it only checks in (an earlier activation).

fn main() {
    let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    println!("server: {:?}", clearspeak_app::online_license::server_url());
    // The Device Code is read in the background; wait for it like the window does.
    clearspeak_app::device_id::start_reading();
    for _ in 0..300 {
        if clearspeak_app::device_id::code().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    println!("device code: {:?}", clearspeak_app::device_id::code());
    if let Some(code) = std::env::args().nth(1) {
        match clearspeak_app::online_license::activate(&code) {
            Ok(name) => println!("activate: OK, licensed to {name}"),
            Err(e) => {
                println!("activate: FAILED: {e}");
                std::process::exit(1);
            }
        }
    }
    let st = clearspeak_app::online_license::checkin_now();
    println!("check-in: status={:?} error={:?} message={:?}", st.status, st.last_error, st.message);
    let devices = clearspeak_app::device_id::texts();
    let token = clearspeak_app::online_license::best_token("", &devices, now());
    match license::status(&token, &clearspeak_app::license_key::PUBLIC_KEY, &devices, now()) {
        license::Status::Licensed(p) => println!(
            "license gate: LICENSED to {} ({:?}); token good for {} h; license ends in {} days",
            p.name,
            p.feat,
            p.exp.saturating_sub(now()) / 3600,
            license::online::license_end(&token).unwrap_or(p.exp).saturating_sub(now()) / 86_400
        ),
        other => println!("license gate: {other:?}"),
    }
    println!("profile line: {:?}", clearspeak_app::online_license::status_line(now()));
}
