//! Custom actions of the ClearSpeak MSI (`app/installer/ClearSpeak.wxs`), a DLL the installer loads.
//!
//! Setup screens:
//!   1. Admin Server + enrolment token. Next runs [`CheckServer`]: it reaches `POST {SERVER}/v2/agent/enrol/check`.
//!      A server certificate this PC does not trust is reported with its fingerprint (`SERVER_CERT_UNTRUSTED=1`,
//!      `SERVER_CERT_THUMB`); once the person ticks "Trust" (`TRUSTCERT=1`) the same certificate is accepted.
//!   2. The person's name. Next runs [`CheckPerson`]: `POST {SERVER}/v2/agent/enrol/person` says whether that name is
//!      an existing person (this PC joins them) or a new one (created at enrolment).
//! Or, instead of an Admin Server, a licence key: [`CheckKey`] checks the key's signature and end date (whether it is
//! for this PC is checked by ClearSpeak itself at first start), or accepts the test code.
//! Install (deferred, as SYSTEM): [`ApplyAgentConfig`] trusts the certificate the person approved (or, for a silent
//! install, the one whose thumbprint `TRUST_THUMBPRINT=` names) and writes `%ProgramData%\ClearSpeak\agent.json`
//! (server, token, person), which the app reads before the registry values.
//!
//! The setup-screen actions always return success: problems are shown through `CS_MSG`, never by failing the install.
//! Nothing here may panic (the release profile aborts on panic, which would take msiexec down).

pub mod util {
    /// "  Asha   Kumar " -> "Asha Kumar".
    pub fn tidy_name(s: &str) -> String {
        s.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// "192.168.1.5/" -> "https://192.168.1.5"; keeps an explicit http:// or https://.
    pub fn tidy_server(s: &str) -> String {
        let s = s.trim().trim_end_matches('/');
        if s.is_empty() {
            return String::new();
        }
        if s.contains("://") { s.to_string() } else { format!("https://{s}") }
    }

    /// (secure, host, port, base path without a trailing slash).
    pub fn split_url(url: &str) -> Result<(bool, String, u16, String), String> {
        let (secure, rest) = if let Some(r) = url.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = url.strip_prefix("http://") {
            (false, r)
        } else {
            return Err(format!("The address must start with https:// ({url})."));
        };
        let (hostport, path) = match rest.find('/') {
            Some(i) => (&rest[..i], rest[i..].trim_end_matches('/')),
            None => (rest, ""),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) if !h.contains(']') || h.ends_with(']') => match p.parse::<u16>() {
                Ok(p) => (h, p),
                Err(_) => return Err(format!("The port in {url} is not a number.")),
            },
            _ => (hostport, if secure { 443 } else { 80 }),
        };
        if host.is_empty() {
            return Err("The address has no server name.".into());
        }
        Ok((secure, host.to_string(), port, path.to_string()))
    }

    pub fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02X}")).collect()
    }

    pub fn unhex(s: &str) -> Option<Vec<u8>> {
        let s = s.trim();
        if s.len() % 2 != 0 {
            return None;
        }
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
    }

    /// The server's own words for a refusal (`{"detail": "..."}`), else "HTTP n".
    pub fn detail(status: u32, body: &str) -> String {
        match serde_json::from_str::<serde_json::Value>(body).ok().and_then(|v| v.get("detail").cloned()) {
            Some(serde_json::Value::String(s)) if !s.is_empty() => s,
            _ => format!("The Admin Server answered HTTP {status}."),
        }
    }

    /// The test code typed in the app's sign-in box (`app/src/dev_code.rs`); setup accepts it the same way.
    pub const TEST_CODE: &str = "1111111111";

    /// "2026-12-02" from unix seconds (UTC), without a date library.
    pub fn day(secs: u64) -> String {
        let days = (secs / 86_400) as i64;
        // Civil-from-days (Howard Hinnant).
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
        format!("{y:04}-{m:02}-{d:02}")
    }

    /// The licence-key screen's verdict: (may go on, the line to show).
    pub fn key_outcome(key: &str, now: u64) -> (bool, String) {
        let key: String = key.split_whitespace().collect();
        if key.is_empty() {
            return (false, "Paste the licence key your admin sent, or go Back and choose another way.".into());
        }
        if key == TEST_CODE {
            return (true, "Test code: every feature for 365 days on this PC (from the first start).".into());
        }
        match license::token::signing_key(&key, &license::PUBLIC_KEY) {
            Err(_) => (false, "That is not a valid ClearSpeak licence key. Copy the whole key your admin sent, without changes.".into()),
            Ok((_, p)) if p.exp <= now => (false, format!("That licence key ended on {}. Ask your admin for a new one.", day(p.exp))),
            Ok((_, p)) => {
                let feats = if p.feat.is_empty() { "no features".to_string() } else { p.feat.join(", ") };
                (true, format!("Licence for {} ({feats}) until {}. It works only on the PC it was made for.", p.name, day(p.exp)))
            }
        }
    }

    /// The text of a person check's answer and whether setup may go on.
    pub fn person_outcome(body: &str, typed: &str) -> (bool, String, String) {
        let v: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
        let name = v.get("name").and_then(|x| x.as_str()).filter(|s| !s.is_empty()).unwrap_or(typed).to_string();
        match v.get("status").and_then(|x| x.as_str()).unwrap_or("") {
            "existing" if v.get("active").and_then(|x| x.as_bool()) == Some(false) => {
                (false, name.clone(), format!("{name} is switched off on the Admin Server. Ask your admin to switch them on."))
            }
            "existing" => (true, name.clone(), format!("Existing person: {name}. This PC will be added to them.")),
            "new" => (true, name.clone(), format!("New person: {name}. They are created on the Admin Server when ClearSpeak first starts.")),
            "ambiguous" => (false, name.clone(), format!("Several people are called {name}. Add your surname, or ask your admin which name to use.")),
            _ => (false, name, "The Admin Server gave an answer this setup does not understand. Update the Admin Server.".into()),
        }
    }
}

#[cfg(windows)]
mod win {
    use super::util::*;
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    type MsiHandle = u32;
    type Handle = isize;

    #[link(name = "msi")]
    extern "system" {
        fn MsiGetPropertyW(h: MsiHandle, name: *const u16, buf: *mut u16, len: *mut u32) -> u32;
        fn MsiSetPropertyW(h: MsiHandle, name: *const u16, value: *const u16) -> u32;
    }
    #[link(name = "winhttp")]
    extern "system" {
        fn WinHttpOpen(agent: *const u16, access: u32, proxy: *const u16, bypass: *const u16, flags: u32) -> Handle;
        fn WinHttpSetTimeouts(h: Handle, resolve: i32, connect: i32, send: i32, receive: i32) -> i32;
        fn WinHttpConnect(session: Handle, server: *const u16, port: u16, reserved: u32) -> Handle;
        fn WinHttpOpenRequest(c: Handle, verb: *const u16, object: *const u16, ver: *const u16, referrer: *const u16, accept: *const *const u16, flags: u32) -> Handle;
        fn WinHttpSetOption(h: Handle, option: u32, buf: *const c_void, len: u32) -> i32;
        fn WinHttpQueryOption(h: Handle, option: u32, buf: *mut c_void, len: *mut u32) -> i32;
        fn WinHttpSendRequest(req: Handle, headers: *const u16, headers_len: u32, opt: *const u8, opt_len: u32, total: u32, ctx: usize) -> i32;
        fn WinHttpReceiveResponse(req: Handle, reserved: *mut u8) -> i32;
        fn WinHttpQueryHeaders(req: Handle, level: u32, name: *const u16, buf: *mut c_void, len: *mut u32, index: *mut u32) -> i32;
        fn WinHttpReadData(req: Handle, buf: *mut u8, to_read: u32, read: *mut u32) -> i32;
        fn WinHttpCloseHandle(h: Handle) -> i32;
    }
    #[link(name = "crypt32")]
    extern "system" {
        fn CertGetCertificateContextProperty(ctx: *const CertContext, prop: u32, data: *mut c_void, len: *mut u32) -> i32;
        fn CertFreeCertificateContext(ctx: *const CertContext) -> i32;
        fn CertOpenStore(provider: *const i8, encoding: u32, prov: usize, flags: u32, para: *const c_void) -> *mut c_void;
        fn CertAddEncodedCertificateToStore(store: *mut c_void, encoding: u32, data: *const u8, len: u32, disposition: u32, out: *mut c_void) -> i32;
        fn CertCloseStore(store: *mut c_void, flags: u32) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetLastError() -> u32;
    }

    #[repr(C)]
    struct CertContext {
        encoding: u32,
        encoded: *const u8,
        encoded_len: u32,
        info: *const c_void,
        store: *const c_void,
    }

    const ERROR_MORE_DATA: u32 = 234;
    const ERROR_INSTALL_FAILURE: u32 = 1603;
    const ERROR_WINHTTP_SECURE_FAILURE: u32 = 12175;
    const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
    const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    const WINHTTP_OPTION_SECURITY_FLAGS: u32 = 31;
    const WINHTTP_OPTION_SERVER_CERT_CONTEXT: u32 = 78;
    // Unknown CA, wrong name, expired, wrong usage: only for fetching the certificate the person then decides about.
    const IGNORE_CERT_ERRORS: u32 = 0x0100 | 0x1000 | 0x2000 | 0x0200;
    const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
    const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
    const CERT_SHA1_HASH_PROP_ID: u32 = 3;
    const CERT_STORE_PROV_SYSTEM_W: usize = 10;
    const CERT_SYSTEM_STORE_LOCAL_MACHINE: u32 = 0x0002_0000;
    const X509_PKCS7_ENCODING: u32 = 0x0001_0001;
    const CERT_STORE_ADD_REPLACE_EXISTING: u32 = 3;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    // ---- MSI properties ----

    fn get(h: MsiHandle, name: &str) -> String {
        let n = wide(name);
        let mut tiny = [0u16; 1];
        let mut len = 0u32;
        // SAFETY: documented two-call pattern; buffers outlive the calls and `len` counts UTF-16 units.
        unsafe {
            let r = MsiGetPropertyW(h, n.as_ptr(), tiny.as_mut_ptr(), &mut len);
            if r != ERROR_MORE_DATA {
                return String::new();
            }
            let mut buf = vec![0u16; len as usize + 1];
            let mut cap = len + 1;
            if MsiGetPropertyW(h, n.as_ptr(), buf.as_mut_ptr(), &mut cap) != 0 {
                return String::new();
            }
            String::from_utf16_lossy(&buf[..(cap as usize).min(buf.len())])
        }
    }

    fn set(h: MsiHandle, name: &str, value: &str) {
        let (n, v) = (wide(name), wide(value));
        // SAFETY: both NUL-terminated and alive for the call.
        unsafe { MsiSetPropertyW(h, n.as_ptr(), v.as_ptr()) };
    }

    // ---- HTTPS ----

    struct H(Handle);
    impl Drop for H {
        fn drop(&mut self) {
            if self.0 != 0 {
                // SAFETY: a handle WinHTTP gave us, closed once.
                unsafe { WinHttpCloseHandle(self.0) };
            }
        }
    }

    struct Reply {
        status: u32,
        body: String,
        /// (SHA-1 thumbprint, DER bytes) of the server's certificate, when asked for.
        cert: Option<(String, Vec<u8>)>,
    }

    /// POST JSON. `Err((win32 error, words))` when no HTTP answer came back.
    fn post(url: &str, path: &str, body: &[u8], ignore_cert: bool) -> Result<Reply, (u32, String)> {
        let (secure, host, port, base) = split_url(url).map_err(|e| (0, e))?;
        let fail = |what: &str| -> (u32, String) {
            // SAFETY: no arguments.
            let e = unsafe { GetLastError() };
            (e, format!("{what} (error {e})"))
        };
        let headers = wide("Content-Type: application/json\r\n");
        // SAFETY: every pointer is a live NUL-terminated UTF-16 string or `body`; handles close in reverse order.
        unsafe {
            let s = H(WinHttpOpen(wide("ClearSpeak-Setup").as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, null(), null(), 0));
            if s.0 == 0 {
                return Err(fail("open"));
            }
            WinHttpSetTimeouts(s.0, 8_000, 8_000, 10_000, 12_000);
            let c = H(WinHttpConnect(s.0, wide(&host).as_ptr(), port, 0));
            if c.0 == 0 {
                return Err(fail("connect"));
            }
            let object = wide(&format!("{base}{path}"));
            let r = H(WinHttpOpenRequest(c.0, wide("POST").as_ptr(), object.as_ptr(), null(), null(), null(), if secure { WINHTTP_FLAG_SECURE } else { 0 }));
            if r.0 == 0 {
                return Err(fail("request"));
            }
            if ignore_cert {
                let flags = IGNORE_CERT_ERRORS;
                WinHttpSetOption(r.0, WINHTTP_OPTION_SECURITY_FLAGS, &flags as *const u32 as *const c_void, 4);
            }
            if WinHttpSendRequest(r.0, headers.as_ptr(), (headers.len() - 1) as u32, body.as_ptr(), body.len() as u32, body.len() as u32, 0) == 0 {
                return Err(fail("send"));
            }
            if WinHttpReceiveResponse(r.0, null_mut()) == 0 {
                return Err(fail("receive"));
            }
            let mut status = 0u32;
            let mut len = 4u32;
            WinHttpQueryHeaders(r.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, null(), &mut status as *mut u32 as *mut c_void, &mut len, null_mut());
            let mut out = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                let mut got = 0u32;
                if WinHttpReadData(r.0, buf.as_mut_ptr(), buf.len() as u32, &mut got) == 0 || got == 0 || out.len() > 65_536 {
                    break;
                }
                out.extend_from_slice(&buf[..got as usize]);
            }
            let cert = if secure { server_cert(r.0) } else { None };
            Ok(Reply { status, body: String::from_utf8_lossy(&out).into_owned(), cert })
        }
    }

    /// SAFETY: `req` is a request handle that completed a TLS handshake.
    unsafe fn server_cert(req: Handle) -> Option<(String, Vec<u8>)> {
        let mut ctx: *const CertContext = null();
        let mut len = std::mem::size_of::<*const CertContext>() as u32;
        if WinHttpQueryOption(req, WINHTTP_OPTION_SERVER_CERT_CONTEXT, &mut ctx as *mut _ as *mut c_void, &mut len) == 0 || ctx.is_null() {
            return None;
        }
        let mut hash = [0u8; 20];
        let mut hlen = 20u32;
        let ok = CertGetCertificateContextProperty(ctx, CERT_SHA1_HASH_PROP_ID, hash.as_mut_ptr() as *mut c_void, &mut hlen);
        let c = &*ctx;
        let der = if c.encoded.is_null() { Vec::new() } else { std::slice::from_raw_parts(c.encoded, c.encoded_len as usize).to_vec() };
        CertFreeCertificateContext(ctx);
        (ok != 0 && !der.is_empty()).then(|| (hex(&hash[..hlen as usize]), der))
    }

    fn trust(der: &[u8]) -> Result<(), String> {
        // SAFETY: the store name is a live NUL-terminated wide string; the store is closed before returning.
        unsafe {
            let root = wide("ROOT");
            let store = CertOpenStore(CERT_STORE_PROV_SYSTEM_W as *const i8, 0, 0, CERT_SYSTEM_STORE_LOCAL_MACHINE, root.as_ptr() as *const c_void);
            if store.is_null() {
                return Err(format!("cannot open the trusted root store (error {})", GetLastError()));
            }
            let ok = CertAddEncodedCertificateToStore(store, X509_PKCS7_ENCODING, der.as_ptr(), der.len() as u32, CERT_STORE_ADD_REPLACE_EXISTING, null_mut());
            let err = GetLastError();
            CertCloseStore(store, 0);
            if ok == 0 { Err(format!("cannot add the certificate (error {err})")) } else { Ok(()) }
        }
    }

    fn words(e: u32, host: &str, raw: &str) -> String {
        match e {
            12007 => format!("Cannot find the server {host}. Check the address."),
            12029 => format!("Cannot connect to {host}. Check the address and that this PC is on the Admin Server's network."),
            12002 => format!("{host} did not answer in time. Check the address and the network."),
            0 => raw.to_string(),
            _ => format!("Cannot reach the Admin Server ({raw})."),
        }
    }

    enum CallErr {
        Untrusted,
        Msg(String),
    }

    /// POST with the certificate rule of the setup screens: a trusted certificate just works; an untrusted one works
    /// only when the person ticked "Trust" for exactly this certificate (same thumbprint as shown to them).
    fn call(h: MsiHandle, server: &str, path: &str, body: &serde_json::Value) -> Result<Reply, CallErr> {
        let bytes = body.to_string().into_bytes();
        let host = split_url(server).map(|p| p.1).unwrap_or_default();
        match post(server, path, &bytes, false) {
            Ok(r) => Ok(r),
            Err((ERROR_WINHTTP_SECURE_FAILURE, _)) => match post(server, path, &bytes, true) {
                Ok(r) => {
                    let Some((thumb, der)) = r.cert.clone() else {
                        return Err(CallErr::Msg("The server's certificate could not be read.".into()));
                    };
                    if get(h, "TRUSTCERT") == "1" && thumb.eq_ignore_ascii_case(get(h, "SERVER_CERT_THUMB").trim()) {
                        set(h, "SERVER_CERT_DER", &hex(&der));
                        Ok(r)
                    } else {
                        set(h, "SERVER_CERT_THUMB", &thumb);
                        set(h, "SERVER_CERT_DER", "");
                        set(h, "TRUSTCERT", "");
                        set(h, "SERVER_CERT_UNTRUSTED", "1");
                        Err(CallErr::Untrusted)
                    }
                }
                Err((e, raw)) => Err(CallErr::Msg(words(e, &host, &raw))),
            },
            Err((e, raw)) => Err(CallErr::Msg(words(e, &host, &raw))),
        }
    }

    pub fn check_server(h: MsiHandle) {
        set(h, "SERVER_OK", "0");
        set(h, "SERVER_CERT_UNTRUSTED", "0");
        let server = tidy_server(&get(h, "SERVER"));
        if server.is_empty() {
            set(h, "CS_MSG", "Enter the Admin Server's address, for example https://192.168.1.10");
            return;
        }
        set(h, "SERVER", &server);
        if let Err(e) = split_url(&server) {
            set(h, "CS_MSG", &e);
            return;
        }
        let token = get(h, "ENROLL").trim().to_string();
        if token.is_empty() {
            set(h, "CS_MSG", "Enter the enrolment token from the Admin Server (Downloads > New installer setting).");
            return;
        }
        set(h, "ENROLL", &token);
        match call(h, &server, "/v2/agent/enrol/check", &serde_json::json!({ "enroll_token": token })) {
            Ok(r) if r.status == 200 => {
                let v: serde_json::Value = serde_json::from_str(&r.body).unwrap_or_default();
                let org = v.get("org").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let team = v.get("team").and_then(|x| x.as_str()).unwrap_or("");
                let mut line = if org.is_empty() { "Connected to the Admin Server.".to_string() } else { format!("Connected to {org}.") };
                if !team.is_empty() {
                    line.push_str(&format!(" New people join the team {team}."));
                }
                set(h, "SERVER_ORG", &org);
                set(h, "SERVER_SUMMARY", &line);
                set(h, "SERVER_OK", "1");
            }
            Ok(r) if r.status == 404 => set(
                h,
                "CS_MSG",
                "This Admin Server is too old for these setup checks. Update the Admin Server, or install with SERVER= and ENROLL= on the command line.",
            ),
            Ok(r) => set(h, "CS_MSG", &detail(r.status, &r.body)),
            Err(CallErr::Untrusted) => set(h, "CS_MSG", "This PC does not trust the Admin Server's certificate."),
            Err(CallErr::Msg(m)) => set(h, "CS_MSG", &m),
        }
    }

    pub fn check_key(h: MsiHandle) {
        set(h, "KEY_OK", "0");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let key: String = get(h, "LICENSE_KEY").split_whitespace().collect();
        let (ok, line) = key_outcome(&key, now);
        if ok {
            set(h, "LICENSE_KEY", &key);
            set(h, "KEY_SUMMARY", &line);
            set(h, "KEY_OK", "1");
        } else {
            set(h, "CS_MSG", &line);
        }
    }

    pub fn check_person(h: MsiHandle) {
        set(h, "PERSON_OK", "0");
        let name = tidy_name(&get(h, "PERSON_NAME"));
        if name.is_empty() {
            set(h, "CS_MSG", "Enter your full name as your admin knows you.");
            return;
        }
        if name.contains('|') || name.chars().count() > 200 {
            set(h, "CS_MSG", "Use a name of up to 200 letters, without the | sign.");
            return;
        }
        set(h, "PERSON_NAME", &name);
        let (server, token) = (get(h, "SERVER"), get(h, "ENROLL"));
        match call(h, &server, "/v2/agent/enrol/person", &serde_json::json!({ "enroll_token": token, "name": name })) {
            Ok(r) if r.status == 200 => {
                let (ok, canonical, line) = person_outcome(&r.body, &name);
                if ok {
                    set(h, "PERSON_NAME", &canonical);
                    set(h, "PERSON_SUMMARY", &line);
                    set(h, "PERSON_OK", "1");
                } else {
                    set(h, "CS_MSG", &line);
                }
            }
            Ok(r) => set(h, "CS_MSG", &detail(r.status, &r.body)),
            Err(CallErr::Untrusted) => set(h, "CS_MSG", "The Admin Server's certificate changed. Go Back and check the server again."),
            Err(CallErr::Msg(m)) => set(h, "CS_MSG", &m),
        }
    }

    /// Deferred, as SYSTEM. CustomActionData: `server|token|person|certificate DER (hex)|thumbprint to trust`.
    pub fn apply(h: MsiHandle) -> u32 {
        let data = get(h, "CustomActionData");
        let parts: Vec<&str> = data.split('|').collect();
        let part = |i: usize| parts.get(i).map(|s| s.trim()).unwrap_or("");
        let (server, token, person, der_hex, thumb) = (tidy_server(part(0)), part(1), tidy_name(part(2)), part(3), part(4));
        let mut der = unhex(der_hex).filter(|d| !d.is_empty());
        if der.is_none() && !thumb.is_empty() && !server.is_empty() {
            // Silent install with TRUST_THUMBPRINT=: fetch the certificate and trust it only if it is that one.
            match post(&server, "/v2/agent/enrol/check", b"{}", true) {
                Ok(Reply { cert: Some((t, d)), .. }) if t.eq_ignore_ascii_case(thumb) => der = Some(d),
                _ => return ERROR_INSTALL_FAILURE,
            }
        }
        if let Some(d) = der {
            if trust(&d).is_err() {
                return ERROR_INSTALL_FAILURE;
            }
        }
        if !server.is_empty() {
            let _ = write_agent_json(&server, token, &person);
        }
        0
    }

    fn write_agent_json(server: &str, token: &str, person: &str) -> std::io::Result<()> {
        let dir = std::path::PathBuf::from(std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into())).join("ClearSpeak");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("agent.json");
        let mut obj = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(t.trim_start_matches('\u{feff}')).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        obj.insert("server_url".into(), server.into());
        if !token.is_empty() {
            obj.insert("enroll_token".into(), token.into());
        }
        if person.is_empty() {
            obj.remove("person_name");
        } else {
            obj.insert("person_name".into(), person.into());
        }
        let text = serde_json::to_string_pretty(&serde_json::Value::Object(obj)).unwrap_or_default();
        std::fs::write(path, text)
    }
}

/// Setup screen 1, Next: check the Admin Server and the enrolment token. Always succeeds (see `SERVER_OK`, `CS_MSG`).
#[cfg(windows)]
#[no_mangle]
pub extern "system" fn CheckServer(h: u32) -> u32 {
    win::check_server(h);
    0
}

/// Setup screen 2, Next: existing or new person. Always succeeds (see `PERSON_OK`, `CS_MSG`).
#[cfg(windows)]
#[no_mangle]
pub extern "system" fn CheckPerson(h: u32) -> u32 {
    win::check_person(h);
    0
}

/// Setup screen "Licence key", Next: check the pasted key (or the test code). Always succeeds (see `KEY_OK`, `CS_MSG`).
#[cfg(windows)]
#[no_mangle]
pub extern "system" fn CheckKey(h: u32) -> u32 {
    win::check_key(h);
    0
}

/// Install (deferred, SYSTEM): trust the approved certificate, write agent.json.
#[cfg(windows)]
#[no_mangle]
pub extern "system" fn ApplyAgentConfig(h: u32) -> u32 {
    win::apply(h)
}

#[cfg(test)]
mod tests {
    use super::util::*;

    #[test]
    fn addresses_are_tidied_and_split() {
        assert_eq!(tidy_server(" 192.193.194.19/ "), "https://192.193.194.19");
        assert_eq!(tidy_server("http://cs.local:8080"), "http://cs.local:8080");
        assert_eq!(split_url("https://192.193.194.19").unwrap(), (true, "192.193.194.19".into(), 443, "".into()));
        assert_eq!(split_url("https://cs.local:8443/admin/").unwrap(), (true, "cs.local".into(), 8443, "/admin".into()));
        assert!(split_url("ftp://x").is_err());
        assert!(split_url("https://cs.local:abc").is_err());
    }

    #[test]
    fn licence_keys_and_the_test_code() {
        assert_eq!(day(0), "1970-01-01");
        assert_eq!(day(1_796_208_000), "2026-12-02");
        assert!(key_outcome("1111111111", 0).0);
        assert!(key_outcome(" 11111 11111 ", 0).0, "spaces and line breaks from copying are ignored");
        assert!(!key_outcome("", 0).0);
        assert!(!key_outcome("CLNAI1.garbage.here", 0).0);
        // A real key signed with a throwaway secret: the built-in public key must refuse it.
        let secret = [7u8; 32];
        let p = license::Payload {
            v: 1, lid: "l".into(), org: "o".into(), uid: "u".into(), name: "Asha".into(), email: String::new(),
            orgname: String::new(), dev: vec![], min: 0, feat: vec!["accent".into()], iat: 1, exp: 2_000_000_000, oc: vec![],
        };
        let forged = license::token::sign(&p, &secret);
        assert!(!key_outcome(&forged, 1_000).0, "only keys signed by ClearSpeak pass");
    }

    #[test]
    fn hex_round_trips() {
        assert_eq!(hex(&[0x96, 0xfc, 0x00]), "96FC00");
        assert_eq!(unhex("96fc00").unwrap(), vec![0x96, 0xfc, 0]);
        assert!(unhex("abc").is_none() && unhex("zz").is_none());
    }

    #[test]
    fn names_and_answers() {
        assert_eq!(tidy_name("  Asha   Kumar "), "Asha Kumar");
        let (ok, n, line) = person_outcome(r#"{"status":"existing","name":"Asha Kumar","active":true}"#, "asha kumar");
        assert!(ok && n == "Asha Kumar" && line.starts_with("Existing person"));
        assert!(!person_outcome(r#"{"status":"existing","name":"A","active":false}"#, "a").0);
        assert!(person_outcome(r#"{"status":"new","name":"Ravi"}"#, "Ravi").0);
        assert!(!person_outcome(r#"{"status":"ambiguous","name":"Ravi"}"#, "Ravi").0);
        assert!(!person_outcome("not json", "Ravi").0);
        assert_eq!(detail(400, r#"{"detail":"This installer's enrol token is not valid any more."}"#), "This installer's enrol token is not valid any more.");
        assert_eq!(detail(500, "oops"), "The Admin Server answered HTTP 500.");
    }
}
