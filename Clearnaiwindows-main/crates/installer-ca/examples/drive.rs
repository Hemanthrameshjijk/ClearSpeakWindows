//! Runs the setup-screen checks against a real MSI session, without the installer's UI: opens the package with
//! `MsiOpenPackageExW`, sets properties as the screens would, and calls `CheckServer` / `CheckPerson` directly.
//!
//!   cargo run --release -p installer-ca --example drive -- <ClearSpeak.msi> NAME=VALUE... ACTION...
//!
//! Each argument with `=` sets a property; any other argument runs that action (CheckServer, CheckPerson) and prints
//! the properties the screens read afterwards.
#[cfg(windows)]
fn main() {
    #[link(name = "msi")]
    extern "system" {
        fn MsiOpenPackageExW(path: *const u16, options: u32, h: *mut u32) -> u32;
        fn MsiCloseHandle(h: u32) -> u32;
        fn MsiSetPropertyW(h: u32, name: *const u16, value: *const u16) -> u32;
        fn MsiGetPropertyW(h: u32, name: *const u16, buf: *mut u16, len: *mut u32) -> u32;
    }
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let get = |h: u32, n: &str| -> String {
        let mut buf = vec![0u16; 8192];
        let mut len = buf.len() as u32;
        // SAFETY: buffer and length match; name is NUL-terminated.
        unsafe { MsiGetPropertyW(h, wide(n).as_ptr(), buf.as_mut_ptr(), &mut len) };
        String::from_utf16_lossy(&buf[..len as usize])
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut h = 0u32;
    // SAFETY: path is NUL-terminated; 1 = MSIOPENPACKAGEFLAGS_IGNOREMACHINESTATE.
    let r = unsafe { MsiOpenPackageExW(wide(&args[0]).as_ptr(), 1, &mut h) };
    assert_eq!(r, 0, "MsiOpenPackageExW failed: {r}");
    for a in &args[1..] {
        if let Some((k, v)) = a.split_once('=') {
            // SAFETY: both NUL-terminated.
            unsafe { MsiSetPropertyW(h, wide(k).as_ptr(), wide(v).as_ptr()) };
            continue;
        }
        let rc = match a.as_str() {
            "CheckServer" => installer_ca::CheckServer(h),
            "CheckPerson" => installer_ca::CheckPerson(h),
            "CheckKey" => installer_ca::CheckKey(h),
            "ApplyAgentConfig" => installer_ca::ApplyAgentConfig(h),
            other => panic!("unknown action {other}"),
        };
        println!("{a} -> {rc}");
        for p in ["KEY_OK", "KEY_SUMMARY", "LICENSE_KEY", "SERVER", "SERVER_OK", "SERVER_CERT_UNTRUSTED", "SERVER_CERT_THUMB", "SERVER_SUMMARY", "PERSON_NAME", "PERSON_OK", "PERSON_SUMMARY", "CS_MSG"] {
            let v = get(h, p);
            if !v.is_empty() {
                println!("   {p} = {v}");
            }
        }
        println!("   SERVER_CERT_DER = {} hex chars", get(h, "SERVER_CERT_DER").len());
    }
    // SAFETY: the handle from MsiOpenPackageExW, closed once.
    unsafe { MsiCloseHandle(h) };
}

#[cfg(not(windows))]
fn main() {}
