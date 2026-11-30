//! `%ProgramData%\ClearSpeak\agent.json`: the Admin Server's address and, optionally, an enrolment token, written by
//! the installer from the Admin Server's Downloads page. Read-only for the app (it never writes ProgramData).
//!
//!     {"server_url": "https://clearspeak.company.local", "enroll_token": "CSE1-....", "update_ring": "everyone"}

use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct AgentConfig {
    pub server_url: String,
    pub enroll_token: String,
    pub update_ring: String,
}

fn path() -> Option<PathBuf> {
    std::env::var_os("ProgramData").map(|d| PathBuf::from(d).join("ClearSpeak").join("agent.json"))
}

/// The file's contents with the address tidied (no trailing slash). `None` when there is no file or it is not JSON.
pub fn load() -> Option<AgentConfig> {
    parse(&std::fs::read_to_string(path()?).ok()?)
}

/// A file the installer wrote may start with a byte-order mark.
pub fn parse(text: &str) -> Option<AgentConfig> {
    let mut c: AgentConfig = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    c.server_url = c.server_url.trim().trim_end_matches('/').to_string();
    c.enroll_token = c.enroll_token.trim().to_string();
    c.update_ring = c.update_ring.trim().to_string();
    Some(c)
}

/// The server address from `agent.json`, or "" when there is none.
pub fn server_url() -> String {
    load().map(|c| c.server_url).unwrap_or_default()
}

/// An `agent.json` exists (the installer set this PC up for an Admin Server).
pub fn present() -> bool {
    path().is_some_and(|p| p.is_file())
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
}
