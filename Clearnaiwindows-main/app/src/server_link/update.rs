//! Updates: when a heartbeat answer names a newer release for this PC's ring, the engine downloads it with a signed
//! `GET /v2/agent/update/<version>`, checks its size and sha256, and then either hands it to the ClearSpeak Updater
//! service (an MSI release on a PC installed with the MSI: installed silently when the agent is not on a call; see
//! `crate::updater` for what the service checks) or the window offers "Update now". Each step is reported with the
//! heartbeat, so the admin sees it on the Updates page.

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

/// Where a release is downloaded to: the updater's hand-off folder for an MSI the updater installs, else the temp
/// folder (the agent starts it with "Update now").
fn target(version: &str, silent: bool, kind: &str) -> Option<PathBuf> {
    if silent {
        return crate::updater::handoff_dir().map(|d| d.join(crate::updater::file_name(version)));
    }
    let ext = if kind == "msi" { "msi" } else { "exe" };
    Some(std::env::temp_dir().join(format!("ClearSpeak-{version}-setup.{ext}")))
}

fn download(client: &super::client::Client, u: &super::heartbeat::UpdateInfo, silent: bool) -> Result<PathBuf, String> {
    let path = target(&u.version, silent, &u.kind).ok_or("no folder for the download")?;
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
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

/// Where this PC's update stands, reported with every heartbeat (the Admin Server's Updates page shows it).
#[derive(Debug, Clone, PartialEq)]
enum Stage {
    Downloading,
    /// Downloaded and checked; handed to the updater as soon as the agent is not on a call.
    Ready { manifest: String },
    /// Handed to the updater at this time (Unix seconds).
    Installing { since: u64 },
    /// The agent is asked ("Update now"): an .exe release, or a PC without the updater service.
    Manual,
    Failed(String),
}

static STAGE: Mutex<Option<(String, Stage)>> = Mutex::new(None);

fn set_stage(version: &str, st: Stage) {
    if let Ok(mut s) = STAGE.lock() {
        *s = Some((version.to_string(), st));
    }
}

/// The heartbeat's `update` field: `{state, version, error}` while an update is under way or failed.
pub fn report() -> Option<serde_json::Value> {
    let (version, st) = STAGE.lock().ok()?.clone()?;
    if version == crate::online_license::APP_VERSION {
        return None; // done: the new version is running
    }
    let (state, error) = match st {
        Stage::Downloading => ("downloading", String::new()),
        Stage::Ready { .. } => ("ready", String::new()),
        Stage::Installing { .. } => ("installing", String::new()),
        Stage::Manual => ("manual", String::new()),
        Stage::Failed(e) => ("failed", e),
    };
    Some(serde_json::json!({"state": state, "version": version, "error": error}))
}

/// Called after every heartbeat: hands a ready release to the updater when the agent is not on a call, and picks up
/// how the install went.
pub fn tick(in_call: bool) {
    let Some((version, st)) = STAGE.lock().ok().and_then(|s| s.clone()) else { return };
    match st {
        Stage::Ready { manifest } if !in_call && !crate::updater::request_pending() => match crate::updater::request(&version, &manifest) {
            Ok(()) => {
                crate::log_info!("[server] ClearSpeak {version} handed to the updater (no call now)");
                set_stage(&version, Stage::Installing { since: super::now_secs() });
            }
            Err(e) => set_stage(&version, Stage::Failed(format!("could not hand the update over: {e}"))),
        },
        Stage::Installing { since } => {
            if let Some(o) = crate::updater::last_outcome().filter(|o| o.version == version && o.at + 5 >= since) {
                if !o.ok {
                    crate::log_info!("[server] ClearSpeak {version} was not installed: {}", o.error);
                    set_stage(&version, Stage::Failed(o.error));
                    if let Ok(mut t) = TRYING.lock() {
                        *t = Some((version.clone(), Instant::now(), false)); // try again in an hour
                    }
                }
                // ok: the MSI closed this engine; the new one reports its own version.
            } else if super::now_secs() > since + 15 * 60 && !crate::updater::request_pending() {
                set_stage(&version, Stage::Failed("the updater did not report back (is the ClearSpeak Updater service running?)".into()));
            }
        }
        _ => {}
    }
}

/// The heartbeat named `u`: fetch it in the background (once), then hand it to the updater (MSI with the updater
/// service installed) or offer it to the agent.
pub fn offer(client: &super::client::Client, u: super::heartbeat::UpdateInfo) {
    let _ = client;
    // Any version but the running one: the admin may pin an older one to roll back.
    if !valid_version(&u.version) || u.version == crate::online_license::APP_VERSION || u.size == 0 || u.size > MAX_SIZE {
        return;
    }
    let busy_with_it = STAGE.lock().ok().and_then(|s| s.clone()).is_some_and(|(v, st)| {
        v == u.version && matches!(st, Stage::Downloading | Stage::Ready { .. } | Stage::Installing { .. } | Stage::Manual)
    });
    if busy_with_it {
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
    let silent = u.kind == "msi" && !u.manifest.is_empty() && crate::updater::present();
    set_stage(&u.version, Stage::Downloading);
    let _ = std::thread::Builder::new().name("clearspeak-update".into()).spawn(move || {
        let Some(client) = super::client::Client::load() else { return };
        crate::log_info!("[server] downloading ClearSpeak {}", u.version);
        let r = download(&client, &u, silent);
        if let Ok(mut t) = TRYING.lock() {
            *t = Some((u.version.clone(), Instant::now(), false));
        }
        match r {
            Ok(_) if silent => {
                crate::log_info!("[server] ClearSpeak {} downloaded and checked; installing when no call is on", u.version);
                set_stage(&u.version, Stage::Ready { manifest: u.manifest.clone() });
            }
            Ok(path) => {
                crate::log_info!("[server] ClearSpeak {} downloaded and checked; offering the update", u.version);
                set_stage(&u.version, Stage::Manual);
                super::update_live(|l| {
                    l.update = Some(crate::ipc::UpdateWire { version: u.version.clone(), notes: u.notes.clone(), path: path.to_string_lossy().into_owned() })
                });
            }
            Err(e) => {
                crate::log_info!("[server] update {} not downloaded ({e}); trying again in an hour", u.version);
                set_stage(&u.version, Stage::Failed(format!("download failed: {e}")));
            }
        }
    });
}

/// "Update now" (the window): starts the installer the engine checked. Windows asks for permission as usual.
pub fn launch(path: &str) -> Result<(), String> {
    let p = Path::new(path);
    let in_temp = p.parent().is_some_and(|d| d == std::env::temp_dir().as_path());
    let name_ok = p.file_name().is_some_and(|n| {
        let n = n.to_string_lossy();
        n.starts_with("ClearSpeak-") && (n.ends_with("-setup.exe") || n.ends_with("-setup.msi"))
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
