//! Updates: when a heartbeat answer names a newer release for this PC's ring, the engine downloads it with a signed
//! `GET /v2/agent/update/<version>` to a temporary file, checks its size and sha256, and the window offers
//! "Update now", which starts the installer. Never installed silently.

use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The version being fetched or last failed, and when: one download at a time, a failed one retried after an hour.
static TRYING: Mutex<Option<(String, Instant, bool)>> = Mutex::new(None);
const RETRY: Duration = Duration::from_secs(3600);
/// Bigger than any installer: a server naming more is refused.
const MAX_SIZE: u64 = 2_000_000_000;

/// A version text that can go into the URL and a file name.
pub fn valid_version(v: &str) -> bool {
    !v.is_empty() && v.len() <= 40 && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

/// sha256 (hex) of a file, read in pieces.
pub fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(super::sign::hex(&h.finalize()))
}

/// The downloaded file is the release the server named. Pure apart from reading the file.
pub fn check_file(path: &Path, size: u64, sha256: &str) -> Result<(), String> {
    let len = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    if len != size {
        return Err(format!("size {len}, expected {size}"));
    }
    let got = file_sha256(path).map_err(|e| e.to_string())?;
    if !got.eq_ignore_ascii_case(sha256.trim()) {
        return Err("checksum does not match".into());
    }
    Ok(())
}

fn target(version: &str) -> PathBuf {
    std::env::temp_dir().join(format!("ClearSpeak-{version}-setup.exe"))
}

fn download(client: &super::client::Client, u: &super::heartbeat::UpdateInfo) -> Result<PathBuf, String> {
    let path = target(&u.version);
    let part = path.with_extension("part");
    let mut f = std::fs::File::create(&part).map_err(|e| e.to_string())?;
    let code = client
        .send("GET", &format!("/v2/agent/update/{}", u.version), b"", "", &mut f, (u.size as usize).saturating_add(1).max(2_000_000))
        .map_err(|e| e.to_string())?;
    drop(f);
    let result = if code != 200 { Err(format!("HTTP {code}")) } else { check_file(&part, u.size, &u.sha256) };
    match result {
        Ok(()) => {
            let _ = std::fs::remove_file(&path);
            std::fs::rename(&part, &path).map_err(|e| e.to_string())?;
            Ok(path)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            Err(e)
        }
    }
}

/// The heartbeat named `u`: fetch it in the background (once), then tell the window.
pub fn offer(client: &super::client::Client, u: super::heartbeat::UpdateInfo) {
    let _ = client;
    if !valid_version(&u.version) || !license::online::older_than(crate::online_license::APP_VERSION, &u.version) || u.size == 0 || u.size > MAX_SIZE {
        return;
    }
    if super::live().update.is_some_and(|w| w.version == u.version) {
        return;
    }
    {
        let Ok(mut t) = TRYING.lock() else { return };
        if let Some((v, at, busy)) = t.as_ref() {
            if *v == u.version && (*busy || at.elapsed() < RETRY) {
                return;
            }
        }
        *t = Some((u.version.clone(), Instant::now(), true));
    }
    let _ = std::thread::Builder::new().name("clearspeak-update".into()).spawn(move || {
        let Some(client) = super::client::Client::load() else { return };
        crate::log_info!("[server] downloading ClearSpeak {}", u.version);
        let r = download(&client, &u);
        if let Ok(mut t) = TRYING.lock() {
            *t = Some((u.version.clone(), Instant::now(), false));
        }
        match r {
            Ok(path) => {
                crate::log_info!("[server] ClearSpeak {} downloaded and checked; offering the update", u.version);
                super::update_live(|l| {
                    l.update = Some(crate::ipc::UpdateWire { version: u.version.clone(), notes: u.notes.clone(), path: path.to_string_lossy().into_owned() })
                });
            }
            Err(e) => crate::log_info!("[server] update {} not downloaded ({e}); trying again in an hour", u.version),
        }
    });
}

/// "Update now" (the window): starts the installer the engine checked. Windows asks for permission as usual.
pub fn launch(path: &str) -> Result<(), String> {
    let p = Path::new(path);
    let in_temp = p.parent().is_some_and(|d| d == std::env::temp_dir().as_path());
    let name_ok = p.file_name().is_some_and(|n| {
        let n = n.to_string_lossy();
        n.starts_with("ClearSpeak-") && n.ends_with("-setup.exe")
    });
    if !in_temp || !name_ok || !p.is_file() {
        return Err("the downloaded update is not there any more".into());
    }
    // Through the shell, so the installer can ask to run as administrator.
    std::process::Command::new("explorer.exe").arg(p).spawn().map(|_| ()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_and_checks() {
        assert!(valid_version("1.5.0"));
        assert!(valid_version("1.5.0-rc1"));
        assert!(!valid_version("../1.5"));
        assert!(!valid_version(""));
        let p = std::env::temp_dir().join(format!("cs-update-test-{}.bin", std::process::id()));
        std::fs::write(&p, b"abc").unwrap();
        assert!(check_file(&p, 3, "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD").is_ok());
        assert!(check_file(&p, 4, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad").is_err());
        assert!(check_file(&p, 3, "00").is_err());
        let _ = std::fs::remove_file(&p);
    }
}
