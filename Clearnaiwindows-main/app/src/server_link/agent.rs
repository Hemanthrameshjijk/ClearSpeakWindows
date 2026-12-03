//! `%ProgramData%\ClearSpeak\agent.json`: the Admin Server's address and, optionally, an enrolment token, written by
//! the installer from the Admin Server's Downloads page. Read-only for the app (it never writes ProgramData).
//! Without that file, the same values come from the registry (`HKLM\SOFTWARE\Policies\ClearSpeak`: `ServerUrl`,
//! `EnrollToken`, `UpdateRing`, `PersonName`), which the MSI (`SERVER=` / `ENROLL=` / `PERSON_NAME=`, or its setup
//! screens) or a Group Policy writes. `person_name` is the person chosen in the installer: at enrolment the Admin
//! Server joins this PC to the existing person of that name, or creates them.
//!
//! ```text
//! {"server_url": "https://clearspeak.company.local", "enroll_token": "CSE1-....", "update_ring": "everyone",
//!  "person_name": "Asha Kumar"}
//! ```

use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct AgentConfig {
    pub server_url: String,
    pub enroll_token: String,
    pub update_ring: String,
    pub person_name: String,
}

fn path() -> Option<PathBuf> {
    std::env::var_os("ProgramData").map(|d| PathBuf::from(d).join("ClearSpeak").join("agent.json"))
}

/// The file's contents with the address tidied (no trailing slash), else the registry values. `None` when neither has
/// a server address (or the file is not JSON).
pub fn load() -> Option<AgentConfig> {
    if let Some(p) = path().filter(|p| p.is_file()) {
        return parse(&std::fs::read_to_string(p).ok()?);
    }
    from_registry()
}

/// A file the installer wrote may start with a byte-order mark.
pub fn parse(text: &str) -> Option<AgentConfig> {
    serde_json::from_str::<AgentConfig>(text.trim_start_matches('\u{feff}')).ok().map(tidy)
}

fn tidy(mut c: AgentConfig) -> AgentConfig {
    c.server_url = c.server_url.trim().trim_end_matches('/').to_string();
    c.enroll_token = c.enroll_token.trim().to_string();
    c.update_ring = c.update_ring.trim().to_string();
    c.person_name = c.person_name.split_whitespace().collect::<Vec<_>>().join(" ");
    c
}

/// The Admin Server address IT set for this PC in `HKLM\SOFTWARE\Policies\ClearSpeak` (users cannot change it): the
/// only one the SYSTEM updater trusts. `agent.json` in ProgramData does not count, as users can create it.
pub fn registry_server_url() -> Option<String> {
    from_registry().map(|c| c.server_url)
}

/// `HKLM\SOFTWARE\Policies\ClearSpeak`, tidied the same way. `None` without a `ServerUrl`.
fn from_registry() -> Option<AgentConfig> {
    let c = tidy(AgentConfig {
        server_url: reg::read("ServerUrl").unwrap_or_default(),
        enroll_token: reg::read("EnrollToken").unwrap_or_default(),
        update_ring: reg::read("UpdateRing").unwrap_or_default(),
        person_name: reg::read("PersonName").unwrap_or_default(),
    });
    (!c.server_url.is_empty()).then_some(c)
}

#[cfg(windows)]
mod reg {
    use windows::core::{w, HSTRING, PCWSTR};
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY};

    pub fn read(name: &str) -> Option<String> {
        let name = HSTRING::from(name);
        let key = w!("SOFTWARE\\Policies\\ClearSpeak");
        let mut size = 0u32;
        // SAFETY: standard two-call pattern: ask for the size, then read into a buffer of that size.
        unsafe {
            RegGetValueW(HKEY_LOCAL_MACHINE, key, PCWSTR(name.as_ptr()), RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY, None, None, Some(&mut size))
                .ok()
                .ok()?;
            let mut buf = vec![0u16; (size as usize).div_ceil(2)];
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key,
                PCWSTR(name.as_ptr()),
                RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
                None,
                Some(buf.as_mut_ptr() as *mut _),
                Some(&mut size),
            )
            .ok()
            .ok()?;
            let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
            Some(String::from_utf16_lossy(&buf[..end]))
        }
    }
}

#[cfg(not(windows))]
mod reg {
    pub fn read(_name: &str) -> Option<String> {
        None
    }
}

/// A value under `HKLM\SOFTWARE\Policies\ClearSpeak` (installer / Group Policy), trimmed; `None` when absent or empty.
pub fn policy_value(name: &str) -> Option<String> {
    reg::read(name).map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// The server address from `agent.json`, or "" when there is none.
pub fn server_url() -> String {
    load().map(|c| c.server_url).unwrap_or_default()
}

/// The installer (or a Group Policy) set this PC up for an Admin Server: `agent.json` or the registry values.
pub fn present() -> bool {
    path().is_some_and(|p| p.is_file()) || from_registry().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_with_bom_and_tidies() {
        let c = parse("\u{feff}{\"server_url\": \" https://cs.local/ \", \"enroll_token\": \"CSE1-x\"}").unwrap();
        assert_eq!(c.server_url, "https://cs.local");
        assert_eq!(c.enroll_token, "CSE1-x");
        assert_eq!(c.update_ring, "");
        assert!(parse("not json").is_none());
        assert_eq!(parse("{}").unwrap(), AgentConfig::default());
    }

    #[test]
    fn the_person_chosen_in_the_installer_is_read_and_tidied() {
        let c = parse("{\"server_url\": \"https://cs.local\", \"person_name\": \"  Asha   Kumar \"}").unwrap();
        assert_eq!(c.person_name, "Asha Kumar");
        assert_eq!(parse("{\"server_url\": \"https://cs.local\"}").unwrap().person_name, "", "older files have none");
    }
}
