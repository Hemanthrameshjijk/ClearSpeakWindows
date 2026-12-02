//! The ClearSpeak Updater service (`clearspeak-updater.exe`, installed by the MSI, runs as LocalSystem): installs the
//! version the admin chose on the Admin Server, without asking the agent (who is normally not an administrator).
//!
//! The engine (running as the agent) downloads the release, checks it, and when the agent is not on a call drops a
//! request into `%ProgramData%\ClearSpeak\updates\` (a folder every user can write to). Nothing in that folder is
//! trusted. Before running anything the service:
//!
//! 1. takes the Admin Server address only from `HKLM\SOFTWARE\Policies\ClearSpeak\ServerUrl` (written by IT through the
//!    MSI or a Group Policy; users cannot change it) and fetches that server's signing key from it over HTTPS
//!    (`GET /v2/updater/key`; Windows checks the certificate). The key every on-prem server has is certified by
//!    ClearSpeak, so "any genuine key" would let one customer's server sign installs for another's PC: only this PC's
//!    own server counts;
//! 2. checks the request's release note (`CLNUPD1.`, signed by that key): version, sha256, size, kind `msi`, at most
//!    [`MAX_AGE_SECS`] old;
//! 3. copies the file into `%ProgramFiles%\ClearSpeak Updates\` (administrators only) and checks the copy's size and
//!    sha256, so the file cannot be swapped after the check;
//! 4. runs `msiexec /i <copy> /qn /norestart` with a log, and writes how it went to `result.json` (the engine reports
//!    it to the server). The MSI stops this service while it upgrades it; the new copy finishes the result on start,
//!    then starts ClearSpeak again in the agent's Windows session (the MSI closed it to replace its files).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const SERVICE_NAME: &str = "ClearSpeakUpdater";
pub const UPDATE_PREFIX: &str = "CLNUPD1.";
/// A release note older than this is not used (a replay of an old genuine one).
pub const MAX_AGE_SECS: u64 = 14 * 86_400;
const REQUEST: &str = "request.json";
const RESULT: &str = "result.json";
const INSTALLING: &str = "installing.json";
const MAX_MSI: u64 = 2_000_000_000;

/// Where the engine leaves a request (and reads the result): `%ProgramData%\ClearSpeak\updates`.
pub fn handoff_dir() -> Option<PathBuf> {
    std::env::var_os("ProgramData").map(|d| PathBuf::from(d).join("ClearSpeak").join("updates"))
}

/// Where the service keeps the copy it installs from: `%ProgramFiles%\ClearSpeak Updates` (administrators only).
pub fn cache_dir() -> Option<PathBuf> {
    std::env::var_os("ProgramFiles").map(|d| PathBuf::from(d).join("ClearSpeak Updates"))
}

/// The updater is installed next to this program (MSI installs): updates go through it, silently.
pub fn present() -> bool {
    std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("clearspeak-updater.exe").is_file())).unwrap_or(false)
}

/// The file name of a release in the hand-off folder.
pub fn file_name(version: &str) -> String {
    format!("ClearSpeak-{version}.msi")
}

/// What the engine asks for.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Request {
    pub version: String,
    /// The release note from the server (`CLNUPD1.`...).
    pub manifest: String,
    /// The agent's Windows session, where ClearSpeak is started again after the install.
    #[serde(default)]
    pub session: u32,
}

/// The signed release note.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Manifest {
    pub v: u32,
    pub org: String,
    pub dev: String,
    pub version: String,
    pub sha256: String,
    pub size: u64,
    pub kind: String,
    pub iat: u64,
}

/// How the last install went (written by the service, read by the engine).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Outcome {
    pub version: String,
    pub ok: bool,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Installing {
    version: String,
    log: String,
    started: u64,
    #[serde(default)]
    session: u32,
}

/// The release note checked against this PC's server key, for `version`. Pure.
pub fn check_manifest(text: &str, key: &[u8; 32], version: &str, now: u64) -> Result<Manifest, String> {
    let body = license::token::open_signed(text, UPDATE_PREFIX, key).ok_or("the release note is not signed by this PC's Admin Server")?;
    let m: Manifest = serde_json::from_slice(&body).map_err(|_| "the release note cannot be read".to_string())?;
    if m.v != 1 || m.kind != "msi" {
        return Err("not an MSI release".into());
    }
    if m.version != version || !crate::server_link::update::valid_version(&m.version) {
        return Err("the release note is for another version".into());
    }
    if m.size == 0 || m.size > MAX_MSI || m.sha256.len() != 64 {
        return Err("the release note is malformed".into());
    }
    if now > m.iat + MAX_AGE_SECS || m.iat > now + 86_400 {
        return Err("the release note is too old".into());
    }
    Ok(m)
}

/// The exit status from an msiexec log ("... success or error status: 1603."), the last one. Pure.
pub fn msi_status(log: &str) -> Option<i32> {
    log.lines().rev().find_map(|l| {
        let i = l.find("success or error status: ")?;
        l[i + "success or error status: ".len()..].trim_end_matches(|c: char| c == '.' || c.is_whitespace()).parse().ok()
    })
}

/// A line explaining an msiexec failure, from its log (the first "Error 1234." or "Note: 1: 1603" line). Pure.
pub fn msi_reason(log: &str) -> Option<String> {
    log.lines()
        .find(|l| l.contains(": Error ") || l.starts_with("Error "))
        .map(|l| l.split_once("Error ").map(|(_, r)| format!("Error {}", r.trim())).unwrap_or_else(|| l.trim().to_string()))
        .map(|s| s.chars().take(300).collect())
}

/// msiexec writes its log in UTF-16 (with a BOM) or ANSI.
pub fn read_log(path: &Path) -> String {
    let Ok(b) = std::fs::read(path) else { return String::new() };
    if b.len() >= 2 && b[0] == 0xFF && b[1] == 0xFE {
        let w: Vec<u16> = b[2..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&w)
    } else {
        String::from_utf8_lossy(&b).into_owned()
    }
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The engine's side: the outcome of the last install, if any.
pub fn last_outcome() -> Option<Outcome> {
    let p = handoff_dir()?.join(RESULT);
    serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()
}

/// The engine's side: asks the service to install `version` (already downloaded into the hand-off folder).
pub fn request(version: &str, manifest: &str) -> std::io::Result<()> {
    let dir = handoff_dir().ok_or_else(|| std::io::Error::other("no ProgramData"))?;
    let body = serde_json::to_vec(&Request { version: version.into(), manifest: manifest.into(), session: my_session() })
        .map_err(std::io::Error::other)?;
    crate::server_link::write_atomic(&dir.join(REQUEST), &body)
}

/// The engine's side: a request is still waiting for the service.
pub fn request_pending() -> bool {
    handoff_dir().is_some_and(|d| d.join(REQUEST).is_file())
}

fn write_outcome(o: &Outcome) {
    if let Some(d) = handoff_dir() {
        let _ = std::fs::create_dir_all(&d);
        let _ = crate::server_link::write_atomic(&d.join(RESULT), &serde_json::to_vec(o).unwrap_or_default());
    }
}

fn log(msg: &str) {
    if let Some(d) = cache_dir() {
        let _ = std::fs::create_dir_all(&d);
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(d.join("updater.log")) {
            let _ = writeln!(f, "[{}] {msg}", now());
        }
    }
}

/// This PC's Admin Server signing key, from the address IT set (HKLM only) over HTTPS.
fn server_key() -> Result<[u8; 32], String> {
    let url = crate::server_link::agent::registry_server_url().ok_or("no Admin Server address in HKLM\\SOFTWARE\\Policies\\ClearSpeak")?;
    crate::online_license::check_url(&url).map_err(|e| e.to_string())?;
    if !url.starts_with("https://") {
        return Err("the Admin Server address is not https".into());
    }
    let mut out = Vec::new();
    let code = crate::online_license::http::send("GET", &format!("{}/v2/updater/key", url.trim_end_matches('/')), b"", "", &[], &mut out, 4096)?;
    if code != 200 {
        return Err(format!("the Admin Server answered {code} for its key"));
    }
    #[derive(Deserialize)]
    struct K {
        key: String,
    }
    let k: K = serde_json::from_slice(&out).map_err(|_| "the Admin Server's key cannot be read".to_string())?;
    use base64::Engine;
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(k.key.trim_end_matches('=')).map_err(|_| "bad key".to_string())?;
    raw.try_into().map_err(|_| "bad key length".to_string())
}

/// The service's start: finishes the result of an install that stopped (upgraded) the previous copy of the service.
pub fn finish_previous() {
    let Some(cache) = cache_dir() else { return };
    let marker = cache.join(INSTALLING);
    let Ok(text) = std::fs::read_to_string(&marker) else { return };
    let Ok(inst) = serde_json::from_str::<Installing>(&text) else {
        let _ = std::fs::remove_file(&marker);
        return;
    };
    let log_text = read_log(Path::new(&inst.log));
    let mine = env!("CARGO_PKG_VERSION");
    let outcome = match msi_status(&log_text) {
        Some(0) | Some(3010) => Outcome { version: inst.version.clone(), ok: true, error: String::new(), at: now() },
        Some(code) => Outcome {
            version: inst.version.clone(),
            ok: false,
            error: format!("msiexec {code}{}", msi_reason(&log_text).map(|r| format!(": {r}")).unwrap_or_default()),
            at: now(),
        },
        None if mine == inst.version => Outcome { version: inst.version.clone(), ok: true, error: String::new(), at: now() },
        None if now() < inst.started + 30 * 60 => return, // still running: look again later
        None => Outcome { version: inst.version.clone(), ok: false, error: "the installer did not finish".into(), at: now() },
    };
    log(&format!("install of {} finished: ok={} {}", outcome.version, outcome.ok, outcome.error));
    write_outcome(&outcome);
    let _ = std::fs::remove_file(&marker);
    // The MSI closed ClearSpeak to replace it (also when it then rolled back): start it again for the agent. A second
    // copy is harmless (the engine allows one per session).
    if inst.session != 0 {
        match start_engine_in(inst.session) {
            Ok(()) => log(&format!("ClearSpeak started again in session {}", inst.session)),
            Err(e) => log(&format!("ClearSpeak not started again in session {}: {e}", inst.session)),
        }
    }
}

/// The Windows session this process runs in (0 when unknown).
pub fn my_session() -> u32 {
    #[cfg(windows)]
    {
        let mut s = 0u32;
        if unsafe { windows::Win32::System::RemoteDesktop::ProcessIdToSessionId(std::process::id(), &mut s) }.is_ok() {
            return s;
        }
    }
    0
}

/// Starts `clearspeak-engine.exe` (next to this program) as the user signed in to `session`, with that user's own
/// environment (so it uses their `%LOCALAPPDATA%`). Needs LocalSystem.
#[cfg(windows)]
fn start_engine_in(session: u32) -> Result<(), String> {
    use windows::core::{HSTRING, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
    use windows::Win32::System::RemoteDesktop::WTSQueryUserToken;
    use windows::Win32::System::Threading::{CreateProcessAsUserW, CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION, STARTUPINFOW};
    let exe = std::env::current_exe().map_err(|e| e.to_string())?.with_file_name("clearspeak-engine.exe");
    if !exe.is_file() {
        return Err("clearspeak-engine.exe is not installed".into());
    }
    let dir = exe.parent().map(|d| d.to_path_buf()).unwrap_or_default();
    unsafe {
        let mut token = HANDLE::default();
        WTSQueryUserToken(session, &mut token).map_err(|e| format!("no user in that session ({e})"))?;
        let mut env: *mut core::ffi::c_void = std::ptr::null_mut();
        let env_ok = CreateEnvironmentBlock(&mut env, Some(token), false).is_ok();
        let mut cmd: Vec<u16> = format!("\"{}\"", exe.display()).encode_utf16().chain(Some(0)).collect();
        let mut desktop: Vec<u16> = r"winsta0\default".encode_utf16().chain(Some(0)).collect();
        let si = STARTUPINFOW { cb: std::mem::size_of::<STARTUPINFOW>() as u32, lpDesktop: PWSTR(desktop.as_mut_ptr()), ..Default::default() };
        let mut pi = PROCESS_INFORMATION::default();
        let r = CreateProcessAsUserW(
            Some(token),
            &HSTRING::from(exe.as_os_str()),
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_UNICODE_ENVIRONMENT,
            if env_ok { Some(env as *const _) } else { None },
            &HSTRING::from(dir.as_os_str()),
            &si,
            &mut pi,
        );
        if env_ok {
            let _ = DestroyEnvironmentBlock(env);
        }
        let _ = CloseHandle(token);
        r.map_err(|e| e.to_string())?;
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
    }
    Ok(())
}

#[cfg(not(windows))]
fn start_engine_in(_session: u32) -> Result<(), String> {
    Err("Windows only".into())
}

/// One look at the hand-off folder: installs a valid request, or records why not. Returns true when msiexec started
/// (the MSI will stop this service shortly).
pub fn run_once() -> bool {
    finish_previous();
    let (Some(hand), Some(cache)) = (handoff_dir(), cache_dir()) else { return false };
    if cache.join(INSTALLING).is_file() {
        return false; // one at a time
    }
    let req_path = hand.join(REQUEST);
    let Ok(text) = std::fs::read(&req_path) else { return false };
    let _ = std::fs::remove_file(&req_path);
    let req: Request = match serde_json::from_slice(&text) {
        Ok(r) if text.len() < 16 * 1024 => r,
        _ => {
            log("request ignored: cannot be read");
            return false;
        }
    };
    match prepare(&req, &hand, &cache) {
        Ok(copy) => start_install(&req.version, &copy, &cache, req.session),
        Err(e) => {
            log(&format!("update {} refused: {e}", req.version));
            write_outcome(&Outcome { version: req.version.clone(), ok: false, error: e, at: now() });
            false
        }
    }
}

/// Checks the request and returns the checked copy to install from.
fn prepare(req: &Request, hand: &Path, cache: &Path) -> Result<PathBuf, String> {
    if !crate::server_link::update::valid_version(&req.version) {
        return Err("bad version".into());
    }
    let key = server_key()?;
    let m = check_manifest(&req.manifest, &key, &req.version, now())?;
    let src = hand.join(file_name(&req.version));
    std::fs::create_dir_all(cache).map_err(|e| e.to_string())?;
    let copy = cache.join(file_name(&req.version));
    std::fs::copy(&src, &copy).map_err(|e| format!("cannot copy the installer: {e}"))?;
    // The copy is checked, not the user-writable original.
    if let Err(e) = crate::server_link::update::check_file(&copy, m.size, &m.sha256) {
        let _ = std::fs::remove_file(&copy);
        return Err(format!("the installer is not the release the server signed ({e})"));
    }
    let _ = std::fs::remove_file(&src);
    Ok(copy)
}

fn start_install(version: &str, msi: &Path, cache: &Path, session: u32) -> bool {
    let log_path = cache.join(format!("install-{version}.log"));
    let _ = std::fs::remove_file(&log_path);
    let marker = Installing { version: version.into(), log: log_path.to_string_lossy().into_owned(), started: now(), session };
    let _ = std::fs::write(cache.join(INSTALLING), serde_json::to_vec(&marker).unwrap_or_default());
    log(&format!("installing {version}"));
    // Older copies of the installer are not needed any more.
    if let Ok(rd) = std::fs::read_dir(cache) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.ends_with(".msi") && n != file_name(version) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let started = std::process::Command::new("msiexec.exe")
        .arg("/i")
        .arg(msi)
        .args(["/qn", "/norestart", "REBOOT=ReallySuppress", "/l*v"])
        .arg(&log_path)
        .spawn();
    match started {
        Ok(_) => true,
        Err(e) => {
            let _ = std::fs::remove_file(cache.join(INSTALLING));
            write_outcome(&Outcome { version: version.into(), ok: false, error: format!("msiexec did not start: {e}"), at: now() });
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: [u8; 32] = [7u8; 32];

    fn note(version: &str, kind: &str, iat: u64) -> String {
        let body = format!(
            r#"{{"dev":"d1","iat":{iat},"kind":"{kind}","org":"o1","sha256":"{}","size":10,"v":1,"version":"{version}"}}"#,
            "a".repeat(64)
        );
        license::token::sign_bytes(UPDATE_PREFIX, body.as_bytes(), &SECRET)
    }

    #[test]
    fn only_a_fresh_msi_note_for_this_version_signed_by_this_servers_key() {
        let key = license::token::public_key_of(&SECRET);
        let now = 1_800_000_000;
        assert_eq!(check_manifest(&note("0.2.0", "msi", now - 60), &key, "0.2.0", now).unwrap().size, 10);
        assert!(check_manifest(&note("0.2.0", "msi", now), &license::token::public_key_of(&[9u8; 32]), "0.2.0", now).is_err(), "another server's key");
        assert!(check_manifest(&note("0.2.0", "msi", now), &key, "0.3.0", now).is_err(), "another version");
        assert!(check_manifest(&note("0.2.0", "exe", now), &key, "0.2.0", now).is_err(), "not an MSI");
        assert!(check_manifest(&note("0.2.0", "msi", now - MAX_AGE_SECS - 1), &key, "0.2.0", now).is_err(), "a replay of an old note");
        let mut bad = note("0.2.0", "msi", now);
        bad.push('x');
        assert!(check_manifest(&bad, &key, "0.2.0", now).is_err(), "tampered");
    }

    #[test]
    fn msiexec_results_from_its_log() {
        let ok = "MSI (s) (98:90) [08:39:20:741]: Windows Installer installed the product. ... Installation success or error status: 0.\r\n";
        assert_eq!(msi_status(ok), Some(0));
        let bad = "Error 1730. You must be an Administrator to remove this application.\nMSI (s): ... Reconfiguration success or error status: 1603.\n";
        assert_eq!(msi_status(bad), Some(1603));
        assert_eq!(msi_reason(bad).as_deref(), Some("Error 1730. You must be an Administrator to remove this application."));
        assert_eq!(msi_status("nothing yet"), None);
    }
}
