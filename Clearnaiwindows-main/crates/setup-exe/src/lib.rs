//! The pure parts of ClearSpeak-Setup.exe (see main.rs), here so they can be tested: the test runner of the exe
//! itself needs administrator rights (its manifest).

pub const MAGIC: &[u8; 8] = b"CSSETUP1";

/// Pure: the payload's place from the file size and its last 16 bytes.
pub fn payload_from_tail(size: u64, tail: &[u8; 16]) -> Option<(u64, u64)> {
    if &tail[8..] != MAGIC {
        return None;
    }
    let len = u64::from_le_bytes(tail[..8].try_into().ok()?);
    let start = size.checked_sub(16)?.checked_sub(len)?;
    (len > 0).then_some((start, len))
}

/// "20261209-134501" in UTC (no clock library needed; the log file only has to be unique and sortable).
pub fn stamp(secs: u64) -> String {
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}{m:02}{d:02}-{:02}{:02}{:02}", rest / 3600, rest / 60 % 60, rest % 60)
}

/// Pure: what follows the program name in a Windows command line (quoted or not).
pub fn after_program(line: &str) -> &str {
    let line = line.trim_start();
    let rest = if let Some(r) = line.strip_prefix('"') {
        r.find('"').map_or("", |i| &r[i + 1..])
    } else {
        line.find(char::is_whitespace).map_or("", |i| &line[i..])
    };
    rest.trim()
}

/// Silent installs (`/qn`, `/quiet`, `/passive` ...) show no message boxes either.
pub fn is_quiet(args: &str) -> bool {
    let a = args.to_ascii_lowercase();
    ["/q", "-q", "/quiet", "-quiet", "/passive", "-passive"]
        .iter()
        .any(|f| a.split_whitespace().any(|w| w == *f || (w.starts_with(f) && (f.ends_with('q')) && w.len() <= 4)))
}

/// ClearSpeak.wxs `UpgradeCode`: every ClearSpeak MSI shares it, whatever its version and product code.
pub const UPGRADE_CODE: &str = "{09A09C0F-B36C-48E5-B9FE-87AE322B44EA}";

/// The flag the Apps & Features entry passes (`clearspeak-uninstall.exe /uninstall`).
pub const UNINSTALL_FLAG: &str = "/uninstall";

/// Pure: the arguments without `/uninstall` (any case), the rest (e.g. `/qn`) passed on to msiexec.
pub fn without_uninstall_flag(args: &str) -> Option<String> {
    let mut found = false;
    let rest: Vec<&str> = args
        .split_whitespace()
        .filter(|w| {
            let hit = w.eq_ignore_ascii_case(UNINSTALL_FLAG) || w.eq_ignore_ascii_case("-uninstall");
            found |= hit;
            !hit
        })
        .collect();
    found.then(|| rest.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_attached_installer() {
        let mut tail = [0u8; 16];
        tail[..8].copy_from_slice(&100u64.to_le_bytes());
        tail[8..].copy_from_slice(MAGIC);
        assert_eq!(payload_from_tail(1_000, &tail), Some((884, 100)));
        assert_eq!(payload_from_tail(50, &tail), None, "length larger than the file");
        tail[15] = b'X';
        assert_eq!(payload_from_tail(1_000, &tail), None, "no magic: nothing attached");
    }

    #[test]
    fn arguments_after_the_program() {
        assert_eq!(after_program(r#""C:\a b\ClearSpeak-Setup.exe" /qn SERVER=https://x"#), "/qn SERVER=https://x");
        assert_eq!(after_program(r"setup.exe"), "");
        assert_eq!(after_program(r#""C:\x.exe""#), "");
        assert_eq!(after_program(r#"C:\x.exe  PERSON_NAME="Asha K""#), r#"PERSON_NAME="Asha K""#);
    }

    #[test]
    fn quiet_flags() {
        assert!(is_quiet("/qn SERVER=x"));
        assert!(is_quiet("/quiet"));
        assert!(is_quiet("/passive"));
        assert!(!is_quiet("SERVER=https://q.example"));
        assert!(!is_quiet(""));
    }

    #[test]
    fn uninstall_flag() {
        assert_eq!(without_uninstall_flag("/uninstall").as_deref(), Some(""));
        assert_eq!(without_uninstall_flag("/Uninstall /qn").as_deref(), Some("/qn"));
        assert_eq!(without_uninstall_flag("/qn -uninstall").as_deref(), Some("/qn"));
        assert_eq!(without_uninstall_flag("/qn SERVER=https://q.example"), None);
        assert_eq!(without_uninstall_flag(""), None);
    }

    #[test]
    fn stamps_are_dates() {
        assert_eq!(stamp(0), "19700101-000000");
        assert_eq!(stamp(1_796_169_600 + 3_723), "20261202-010203");
    }
}
