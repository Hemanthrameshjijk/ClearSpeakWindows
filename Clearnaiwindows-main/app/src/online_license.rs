//! Online license: activate with a one-time code from the admin, then check in with the license server every few hours.
//!
//! * The window calls [`activate`] when the person types a code (Profile or sign-in page).
//! * The engine runs [`spawn_checkin_thread`]: each check-in brings a fresh short-lived token (it lasts the
//!   organisation's "days a PC may stay offline"), the admin's message, and whether this PC was revoked.
//! * [`best_token`] picks what the license gate checks: the online token or a license pasted by hand, whichever is
//!   newer and valid here. A PC the server revoked stops at once.
//!
//! Everything lives in its own file, `%LOCALAPPDATA%\ClearSpeak\online.json`, not in settings.json: the window saves
//! its whole settings at any moment, and must never overwrite a token the engine just received (or the other way).
//! The PC's private key and the token are DPAPI-protected in that file.
//!
//! Server address: `CLEARSPEAK_LICENSE_URL` at run time (testing), else the Admin Server in
//! `%ProgramData%\ClearSpeak\agent.json` (see `server_link::agent`), else the one saved at activation, else the one
//! built in (`CLEARSPEAK_LICENSE_URL` when the exe was compiled). None = activation codes are not offered.

use std::path::PathBuf;
use std::time::Duration;

use license::online::{self, ActivateReply, CheckinReply, DeviceKey};
use serde::{Deserialize, Serialize};

const FILE: &str = "online.json";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct OnlineState {
    pub server_url: String,
    pub device_id: String,
    /// DPAPI-protected secret of this PC's key.
    pub key: String,
    /// DPAPI-protected latest token from the server.
    pub token: String,
    pub license_id: String,
    pub last_checkin: u64,
    /// When the engine should check in next (unix s).
    pub next_due: u64,
    pub failures: u32,
    /// active | revoked | moved | suspended | expired | "" (never checked in)
    pub status: String,
    pub message: String,
    pub min_app_version: String,
    /// Why the last check-in did not get through (no internet, server down...). Cleared on success.
    pub last_error: String,
    /// Last check-in time this PC sent; the next one must be larger.
    pub last_ts: u64,
}

impl OnlineState {
    pub fn activated(&self) -> bool {
        !self.device_id.is_empty()
    }
}

fn path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("ClearSpeak").join(FILE))
}

pub fn load() -> OnlineState {
    path().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save(s: &OnlineState) {
    let Some(p) = path() else { return };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = p.with_extension("json.tmp");
    let ok = serde_json::to_string_pretty(s).ok().and_then(|t| std::fs::write(&tmp, t).ok()).and_then(|_| std::fs::rename(&tmp, &p).ok());
    if ok.is_none() {
        crate::log_error!("[online-license] could not save {}", p.display());
    }
}

/// Forget the activation on this PC (Sign out). The server keeps the device until an admin revokes it.
pub fn forget() {
    if let Some(p) = path() {
        let _ = std::fs::remove_file(p);
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The license server's address, or "" when this build has none.
pub fn server_url() -> String {
    if let Ok(u) = std::env::var("CLEARSPEAK_LICENSE_URL") {
        if !u.trim().is_empty() {
            return u.trim().trim_end_matches('/').to_string();
        }
    }
    // The Admin Server the installer set up (`%ProgramData%\ClearSpeak\agent.json`).
    let admin = crate::server_link::agent::server_url();
    if !admin.is_empty() {
        return admin;
    }
    let saved = load().server_url;
    if !saved.is_empty() {
        return saved;
    }
    option_env!("CLEARSPEAK_LICENSE_URL").unwrap_or("").trim().trim_end_matches('/').to_string()
}

/// Only https, except a server on this PC (testing): licenses and keys never travel in the clear.
pub(crate) fn check_url(url: &str) -> Result<(), String> {
    let (secure, host, _, _) = crate::vicidial::split_url(url).map_err(|_| "The license server address is not valid.".to_string())?;
    if secure || host == "localhost" || host == "127.0.0.1" {
        Ok(())
    } else {
        Err("The license server address must start with https://".to_string())
    }
}

/// The token the license gate should check: the online one or the one pasted by hand (`settings_token`), whichever
/// is valid on this PC and newer. A PC the server revoked or moved gets a token that never verifies (license ended).
pub fn best_token(settings_token: &str, devices: &[String], now: u64) -> String {
    pick(settings_token, &load(), devices, now)
}

fn pick(settings_token: &str, st: &OnlineState, devices: &[String], now: u64) -> String {
    let pk = &crate::license_key::PUBLIC_KEY;
    let lid_of = |t: &str| license::token::verify(t, pk, devices, u64::MAX / 2).err().and_then(|e| match e {
        license::TokenError::Expired(p) => Some(p.lid),
        _ => None,
    });
    if matches!(st.status.as_str(), "revoked" | "moved") {
        // The hand-pasted license only still counts if it is a different license (an admin sent a new one by hand).
        let same = license::token::verify(settings_token, pk, devices, now).map(|p| p.lid).ok().or_else(|| lid_of(settings_token));
        return match same {
            Some(l) if l != st.license_id => settings_token.to_string(),
            _ => "revoked".to_string(),
        };
    }
    let online = crate::dpapi::unprotect(&st.token);
    let a = license::token::verify(settings_token, pk, devices, now).ok();
    let b = license::token::verify(&online, pk, devices, now).ok();
    match (a, b) {
        (Some(x), Some(y)) => if y.iat >= x.iat { online } else { settings_token.to_string() },
        (None, Some(_)) => online,
        (Some(_), None) => settings_token.to_string(),
        (None, None) if !settings_token.trim().is_empty() => settings_token.to_string(),
        (None, None) => online,
    }
}

/// One line for the Profile page, e.g. "Online: last check-in 2 h ago". None when this PC was not activated online.
pub fn status_line(now: u64) -> Option<String> {
    let st = load();
    if !st.activated() && st.status.is_empty() {
        return None;
    }
    Some(match st.status.as_str() {
        "revoked" => "Your admin switched off ClearSpeak on this PC. Ask them for a new activation code.".to_string(),
        "moved" => "This license was moved to another PC. Ask your admin for a new activation code.".to_string(),
        "suspended" => "Your organisation's ClearSpeak account is paused. Ask your admin.".to_string(),
        "expired" => "Your license has ended. Ask your admin to renew it.".to_string(),
        _ => {
            let ago = now.saturating_sub(st.last_checkin);
            let when = if st.last_checkin == 0 {
                "not yet".to_string()
            } else if ago < 3600 {
                format!("{} min ago", (ago / 60).max(1))
            } else if ago < 86_400 {
                format!("{} h ago", ago / 3600)
            } else {
                format!("{} days ago", ago / 86_400)
            };
            if st.last_error.is_empty() {
                format!("Online: last check-in {when}")
            } else {
                format!("Offline: last check-in {when}. Connect to the internet so ClearSpeak keeps working.")
            }
        }
    })
}

/// The admin's message and an update request, for the Profile page.
pub fn notices() -> Vec<String> {
    let st = load();
    let mut out = Vec::new();
    if !st.message.is_empty() {
        out.push(format!("From your admin: {}", st.message));
    }
    if online::older_than(APP_VERSION, &st.min_app_version) {
        out.push(format!("Please update ClearSpeak (this is version {APP_VERSION}, version {} or newer is needed).", st.min_app_version));
    }
    out
}

/// Activates this PC with `code`. Blocking (network): call it off the UI thread. Ok = the name the license is for.
pub fn activate(code: &str) -> Result<String, String> {
    let url = server_url();
    if url.is_empty() {
        return Err("This copy of ClearSpeak has no license server set. Ask your admin for a license instead.".to_string());
    }
    check_url(&url)?;
    let device_code = crate::device_id::code().ok_or("Still reading this PC's details. Try again in a few seconds.")?;
    let key = DeviceKey::generate();
    let body = online::activate_body(code, &device_code, &key, APP_VERSION);
    let (status, text) = http::post(&format!("{url}/v1/agent/activate"), body.as_bytes(), &[]).map_err(|e| {
        crate::log_info!("[online-license] activation could not reach the server: {e}");
        "Could not reach the license server. Check the internet connection and try again.".to_string()
    })?;
    if status != 200 {
        crate::log_info!("[online-license] activation refused: HTTP {status}");
        return Err(online::error_detail(&text).unwrap_or_else(|| format!("The license server refused (HTTP {status}).")));
    }
    let r: ActivateReply = serde_json::from_str(&text).map_err(|_| "The license server sent an answer ClearSpeak does not understand.".to_string())?;
    let name = store_activation(url, r, &key)?;
    crate::log_info!("[online-license] activated");
    Ok(name)
}

/// Checks the token of an activation (or an Admin Server enrolment, same answer) and saves it with this PC's key, so
/// check-ins start. Ok = the name the license is for.
pub(crate) fn store_activation(url: String, r: ActivateReply, key: &DeviceKey) -> Result<String, String> {
    let p = license::token::verify(&r.token, &crate::license_key::PUBLIC_KEY, &crate::device_id::texts(), now_secs())
        .map_err(|e| format!("The license from the server does not work on this PC ({e})."))?;
    let now = now_secs();
    save(&OnlineState {
        server_url: url,
        device_id: r.device_id,
        key: crate::dpapi::protect(&key.to_secret_text()),
        token: crate::dpapi::protect(&r.token),
        license_id: r.license_id,
        last_checkin: now,
        next_due: now + online::next_checkin_secs(r.checkin_hours, jitter()),
        status: "active".to_string(),
        ..Default::default()
    });
    crate::log_info!("[online-license] license {} saved", p.lid);
    Ok(p.name)
}

fn jitter() -> f64 {
    // No rand crate in the app: the low bits of the clock are random enough to spread check-ins.
    (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0) % 1000) as f64 / 1000.0
}

/// One check-in now. Returns the state after it (also saved).
pub fn checkin_now() -> OnlineState {
    let mut st = load();
    if !st.activated() {
        return st;
    }
    let now = now_secs();
    let result = (|| -> Result<CheckinReply, (bool, String)> {
        check_url(&st.server_url).map_err(|e| (false, e))?;
        let key = DeviceKey::from_secret_text(&crate::dpapi::unprotect(&st.key)).ok_or((false, "this PC's key is unreadable".to_string()))?;
        let ts = now.max(st.last_ts + 1);
        st.last_ts = ts;
        let (body, sig) = online::checkin_request(&st.device_id, ts, APP_VERSION, &key);
        let (status, text) = http::post(&format!("{}/v1/agent/checkin", st.server_url), &body, &[("X-Signature", &sig)]).map_err(|e| (true, e))?;
        match status {
            200 => serde_json::from_str(&text).map_err(|_| (true, "unreadable answer".to_string())),
            401 => Err((false, "unknown".to_string())),
            _ => Err((true, online::error_detail(&text).unwrap_or_else(|| format!("HTTP {status}")))),
        }
    })();
    // Sign-out (file removed) while the request was out: leave it removed.
    if !load().activated() {
        return load();
    }
    match result {
        Ok(r) => {
            st.last_checkin = now;
            st.failures = 0;
            st.last_error.clear();
            st.message = r.message.clone().unwrap_or_default();
            st.min_app_version = r.min_app_version.clone();
            st.status = r.status.clone();
            if let Some(t) = &r.token {
                st.token = crate::dpapi::protect(t);
            }
            if r.stop_now() {
                st.token.clear();
                st.device_id.clear(); // no more check-ins: this activation is over
            }
            st.next_due = now + online::next_checkin_secs(r.checkin_hours, jitter());
            crate::log_info!("[online-license] check-in: {}", r.status);
        }
        Err((_, e)) if e == "unknown" => {
            // The server does not know this PC (deleted, or another server): stop and ask for a new code.
            crate::log_info!("[online-license] check-in: this PC is not known to the server");
            st.status = "revoked".to_string();
            st.token.clear();
            st.device_id.clear();
        }
        Err((_, e)) => {
            st.failures += 1;
            st.last_error = e.clone();
            st.next_due = now + online::retry_secs(st.failures);
            crate::log_info!("[online-license] check-in failed ({e}); retry in {} min", online::retry_secs(st.failures) / 60);
        }
    }
    save(&st);
    st
}

/// The engine's background check-in: at start, then whenever one is due. Cheap when not activated (one small file read
/// a minute).
pub fn spawn_checkin_thread() {
    let _ = std::thread::Builder::new().name("online-license".into()).spawn(|| {
        // Give the PC a moment after sign-in (network, Wi-Fi) before the first try.
        std::thread::sleep(Duration::from_secs(20));
        loop {
            let st = load();
            if st.activated() && now_secs() >= st.next_due {
                checkin_now();
            }
            std::thread::sleep(Duration::from_secs(60));
        }
    });
}

/// HTTPS through Windows (WinHTTP): uses the PC's proxy settings like the browser. Also used by `server_link`.
pub(crate) mod http {
    use std::io::Write;

    /// Most a JSON answer may be (a bigger one is cut here and then fails to parse).
    pub const MAX_TEXT: usize = 64 * 1024;

    /// POST a JSON body; the status and the answer as text.
    pub fn post(url: &str, body: &[u8], headers: &[(&str, &str)]) -> Result<(u32, String), String> {
        let mut out = Vec::new();
        let code = send("POST", url, body, "application/json", headers, &mut out, MAX_TEXT)?;
        Ok((code, String::from_utf8_lossy(&out).into_owned()))
    }

    /// Any request: `content_type` empty = no Content-Type header (a GET). The answer's bytes go to `sink`. Past `max`
    /// bytes a small answer (`max` under 1 MB) is cut off there, a bigger one (a download) is an error, so a cut-off
    /// file is never taken for a whole one.
    #[cfg(windows)]
    pub fn send(
        method: &str,
        url: &str,
        body: &[u8],
        content_type: &str,
        headers: &[(&str, &str)],
        sink: &mut dyn Write,
        max: usize,
    ) -> Result<u32, String> {
        win::send(method, url, body, content_type, headers, sink, max)
    }

    #[cfg(not(windows))]
    pub fn send(
        _method: &str,
        _url: &str,
        _body: &[u8],
        _content_type: &str,
        _headers: &[(&str, &str)],
        _sink: &mut dyn Write,
        _max: usize,
    ) -> Result<u32, String> {
        Err("not supported on this platform".into())
    }

    #[cfg(windows)]
    mod win {
        use std::io::Write;
        type Handle = isize;

        #[link(name = "winhttp")]
        extern "system" {
            fn WinHttpOpen(agent: *const u16, access: u32, proxy: *const u16, bypass: *const u16, flags: u32) -> Handle;
            fn WinHttpSetTimeouts(h: Handle, resolve: i32, connect: i32, send: i32, receive: i32) -> i32;
            fn WinHttpConnect(session: Handle, server: *const u16, port: u16, reserved: u32) -> Handle;
            fn WinHttpOpenRequest(
                connect: Handle,
                verb: *const u16,
                object: *const u16,
                version: *const u16,
                referrer: *const u16,
                accept: *const *const u16,
                flags: u32,
            ) -> Handle;
            fn WinHttpSendRequest(req: Handle, headers: *const u16, headers_len: u32, opt: *const u8, opt_len: u32, total: u32, ctx: usize) -> i32;
            fn WinHttpReceiveResponse(req: Handle, reserved: *mut u8) -> i32;
            fn WinHttpQueryHeaders(req: Handle, level: u32, name: *const u16, buf: *mut u8, len: *mut u32, index: *mut u32) -> i32;
            fn WinHttpReadData(req: Handle, buf: *mut u8, to_read: u32, read: *mut u32) -> i32;
            fn WinHttpCloseHandle(h: Handle) -> i32;
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GetLastError() -> u32;
        }

        const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
        const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
        const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
        const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
        /// Answers up to this size are small (JSON): cut off past `max` like before, never an error.
        const SMALL: usize = 1_000_000;

        fn wide(s: &str) -> Vec<u16> {
            s.encode_utf16().chain(std::iter::once(0)).collect()
        }

        struct H(Handle);
        impl Drop for H {
            fn drop(&mut self) {
                if self.0 != 0 {
                    // SAFETY: a handle WinHTTP returned, closed once.
                    unsafe { WinHttpCloseHandle(self.0) };
                }
            }
        }

        fn check(h: Handle, what: &str) -> Result<H, String> {
            if h == 0 {
                // SAFETY: no arguments.
                Err(format!("{what} failed (error {})", unsafe { GetLastError() }))
            } else {
                Ok(H(h))
            }
        }

        fn ok(r: i32, what: &str) -> Result<(), String> {
            if r == 0 {
                // SAFETY: no arguments. 12002 = timeout, 12007 = name not resolved, 12029 = cannot connect,
                // 12175 = certificate problem.
                Err(format!("{what} failed (error {})", unsafe { GetLastError() }))
            } else {
                Ok(())
            }
        }

        pub fn send(
            method: &str,
            url: &str,
            body: &[u8],
            content_type: &str,
            extra: &[(&str, &str)],
            sink: &mut dyn Write,
            max: usize,
        ) -> Result<u32, String> {
            let (secure, host, port, path) = crate::vicidial::split_url(url)?;
            let null = std::ptr::null();
            let mut headers = String::new();
            if !content_type.is_empty() {
                headers.push_str(&format!("Content-Type: {content_type}\r\n"));
            }
            for (k, v) in extra {
                headers.push_str(&format!("{k}: {v}\r\n"));
            }
            let headers = wide(&headers);
            let hdr_len = (headers.len() - 1) as u32;
            // A big upload or download needs longer than a check-in.
            let long = body.len() > SMALL || max > SMALL;
            let (send_ms, recv_ms) = if long { (120_000, 120_000) } else { (10_000, 15_000) };
            // SAFETY: every pointer is a NUL-terminated UTF-16 string (or `body`) that outlives the call, or null where
            // allowed; handles are closed by `H` in reverse order of creation.
            unsafe {
                let session = check(WinHttpOpen(wide("ClearSpeak").as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, null, null, 0), "open")?;
                WinHttpSetTimeouts(session.0, 10_000, 10_000, send_ms, recv_ms);
                let conn = check(WinHttpConnect(session.0, wide(&host).as_ptr(), port, 0), "connect")?;
                let flags = if secure { WINHTTP_FLAG_SECURE } else { 0 };
                let req = check(
                    WinHttpOpenRequest(conn.0, wide(method).as_ptr(), wide(&path).as_ptr(), null, null, std::ptr::null(), flags),
                    "request",
                )?;
                let hdr_ptr = if hdr_len > 0 { headers.as_ptr() } else { null };
                let body_ptr = if body.is_empty() { std::ptr::null() } else { body.as_ptr() };
                ok(WinHttpSendRequest(req.0, hdr_ptr, hdr_len, body_ptr, body.len() as u32, body.len() as u32, 0), "send")?;
                ok(WinHttpReceiveResponse(req.0, std::ptr::null_mut()), "receive")?;
                let mut code = 0u32;
                let mut len = 4u32;
                ok(
                    WinHttpQueryHeaders(
                        req.0,
                        WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                        null,
                        &mut code as *mut u32 as *mut u8,
                        &mut len,
                        std::ptr::null_mut(),
                    ),
                    "status",
                )?;
                let mut total = 0usize;
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    let mut n = 0u32;
                    ok(WinHttpReadData(req.0, buf.as_mut_ptr(), buf.len() as u32, &mut n), "read")?;
                    if n == 0 {
                        break;
                    }
                    if total + n as usize > max {
                        if max > SMALL {
                            return Err("the answer is bigger than expected".into());
                        }
                        break;
                    }
                    total += n as usize;
                    sink.write_all(&buf[..n as usize]).map_err(|e| format!("write failed: {e}"))?;
                }
                Ok(code)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_https_or_this_pc() {
        assert!(check_url("https://license.example.com").is_ok());
        assert!(check_url("http://127.0.0.1:8000").is_ok());
        assert!(check_url("http://localhost:8000").is_ok());
        assert!(check_url("http://192.168.1.5:8000").is_err());
        assert!(check_url("ftp://x").is_err());
    }

    #[test]
    fn revoked_pc_gets_no_license_even_with_an_old_token() {
        let st = OnlineState { status: "revoked".into(), license_id: "lic-1".into(), ..Default::default() };
        assert_eq!(pick("", &st, &[], 0), "revoked");
        assert!(matches!(license::status(&pick("", &st, &[], 0), &crate::license_key::PUBLIC_KEY, &[], 0), license::Status::Ended));
    }

    #[test]
    fn nothing_stored_means_sign_in() {
        assert_eq!(pick("", &OnlineState::default(), &[], 0), "");
    }

    #[test]
    fn a_stored_but_broken_token_still_counts_as_ended_not_sign_in() {
        assert_eq!(pick("CLNAI1.bad.bad", &OnlineState::default(), &[], 0), "CLNAI1.bad.bad");
    }
}
