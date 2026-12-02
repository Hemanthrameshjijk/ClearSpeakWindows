//! Logs to the Admin Server: every finished day's lines of the engine's and the window's logs (and of their rolled-over
//! `.old` files), gzipped, to `POST /v2/agent/logs?name=<file>&day=<YYYY-MM-DD>`. Days missed while the PC was off or
//! offline are sent when it is back (up to [`CATCH_UP_DAYS`]); today's and yesterday's at once for `collect_logs`.
//! Only with a server and the policy's `log_upload` on (the default).
//!
//! The log shares (`logging::DEFAULT_LOG_SHARES`) are replaced only when a valid policy from the server says
//! `log_upload`: without a server, or with a server that sent no policy, logs keep going to the shares as before.

use std::io::Write;
use std::path::Path;

/// The logs this app writes in its data folder (engine, window).
pub const LOG_NAMES: [&str; 2] = ["clearspeak.log", "clearspeak-window.log"];
const MAX_UPLOAD: usize = 20 * 1024 * 1024;
const SENT_FILE: &str = "logs_sent.json";
/// How far back missed days are still sent.
pub const CATCH_UP_DAYS: usize = 14;

/// The logs go to the server instead of the shares: a server, and its policy says so.
pub fn replace_shares() -> bool {
    super::has_server() && super::policy::current().is_some_and(|p| p.settings.log_upload)
}

/// The lines of `day` ("2026-11-29") in a log whose lines start with "[2026-11-29 18:20:31.547]". A line that does
/// not start with "[" (a continuation) goes with the line before it. Pure.
pub fn day_lines(text: &str, day: &str) -> String {
    let prefix = format!("[{day} ");
    let mut out = String::new();
    let mut keep = false;
    for line in text.lines() {
        if line.starts_with('[') {
            keep = line.starts_with(&prefix);
        }
        if keep {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

pub fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let _ = e.write_all(bytes);
    e.finish().unwrap_or_default()
}

/// Days since 1970-01-01 of a calendar date, and back (proleptic Gregorian).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { yoe + era * 400 + 1 } else { yoe + era * 400 }, m, d)
}

/// "2026-11-30" -> "2026-11-29". Pure.
pub fn previous_day(day: &str) -> Option<String> {
    let mut it = day.split('-');
    let (y, m, d) = (it.next()?.parse().ok()?, it.next()?.parse().ok()?, it.next()?.parse().ok()?);
    let (y, m, d) = civil_from_days(days_from_civil(y, m, d) - 1);
    Some(format!("{y:04}-{m:02}-{d:02}"))
}

/// Today on this PC's clock and time zone, as the log writes it.
#[cfg(windows)]
pub fn today() -> String {
    // SAFETY: GetLocalTime only fills the struct it returns.
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:04}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay)
}

#[cfg(not(windows))]
pub fn today() -> String {
    let (y, m, d) = civil_from_days((super::now_secs() / 86_400) as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Uploads `day`'s lines of each log in `dir`. Ok when every log that has lines for that day was stored.
pub fn upload_day(client: &super::client::Client, dir: &Path, day: &str) -> Result<(), super::client::CallError> {
    for name in LOG_NAMES {
        // The rolled-over file first (older lines), then the current one.
        let mut bytes = std::fs::read(dir.join(format!("{name}.old"))).unwrap_or_default();
        match std::fs::read(dir.join(name)) {
            Ok(b) => bytes.extend_from_slice(&b),
            Err(_) if bytes.is_empty() => continue,
            Err(_) => {}
        }
        let lines = day_lines(&String::from_utf8_lossy(&bytes), day);
        if lines.is_empty() {
            continue;
        }
        let mut gz = gzip(lines.as_bytes());
        if gz.len() > MAX_UPLOAD {
            // Keep the end of the day (the newest lines say most about a problem).
            let keep = lines.len() * MAX_UPLOAD / gz.len() / 2;
            gz = gzip(&lines.as_bytes()[lines.len() - keep.min(lines.len())..]);
        }
        let _: serde_json::Value = client.post_raw(&format!("/v2/agent/logs?name={name}&day={day}"), &gz, "application/gzip")?;
    }
    Ok(())
}

fn last_sent() -> String {
    super::local_file(SENT_FILE)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v["day"].as_str().map(str::to_string))
        .unwrap_or_default()
}

/// The finished days still to send, oldest first: the days after `last_sent` up to yesterday, at most
/// [`CATCH_UP_DAYS`] of them. Pure.
pub fn days_to_send(last_sent: &str, today: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut day = today.to_string();
    while out.len() < CATCH_UP_DAYS {
        let Some(prev) = previous_day(&day) else { break };
        if prev.as_str() <= last_sent {
            break;
        }
        out.push(prev.clone());
        day = prev;
    }
    out.reverse();
    out
}

/// Every finished day not sent yet, oldest first, when the policy allows. Called by the link thread every few
/// minutes and as soon as the connection comes back; stops at the first failure and carries on from there later.
pub fn daily(client: &super::client::Client, dir: &Path) {
    if !super::outbox::enabled() || !super::policy::settings().log_upload {
        return;
    }
    for day in days_to_send(&last_sent(), &today()) {
        match upload_day(client, dir, &day) {
            Ok(()) => {
                if let Some(p) = super::local_file(SENT_FILE) {
                    let _ = super::write_atomic(&p, serde_json::json!({ "day": day }).to_string().as_bytes());
                }
                crate::log_info!("[server] logs of {day} uploaded");
            }
            Err(e) => {
                crate::log_info!("[server] logs of {day} not uploaded ({e}); trying again later");
                return;
            }
        }
    }
}

/// `collect_logs`: today's and yesterday's logs now.
pub fn collect(client: &super::client::Client, dir: &Path) -> Result<(), String> {
    if !super::policy::settings().log_upload {
        return Err("log upload is off in this PC's policy".into());
    }
    let today = today();
    upload_day(client, dir, &today).map_err(|e| e.to_string())?;
    if let Some(y) = previous_day(&today) {
        upload_day(client, dir, &y).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_days_lines_with_their_continuations() {
        let log = "[2026-11-29 23:59:59.000] [INFO] a\n  more of a\n[2026-11-30 00:00:01.000] [INFO] b\n[2026-11-29 10:00:00.000] [INFO] c\n";
        assert_eq!(day_lines(log, "2026-11-29"), "[2026-11-29 23:59:59.000] [INFO] a\n  more of a\n[2026-11-29 10:00:00.000] [INFO] c\n");
        assert_eq!(day_lines(log, "2026-11-30"), "[2026-11-30 00:00:01.000] [INFO] b\n");
        assert_eq!(day_lines(log, "2026-11-28"), "");
    }

    #[test]
    fn previous_days_across_months_and_years() {
        assert_eq!(previous_day("2026-11-30").as_deref(), Some("2026-11-29"));
        assert_eq!(previous_day("2026-03-01").as_deref(), Some("2026-02-28"));
        assert_eq!(previous_day("2028-03-01").as_deref(), Some("2028-02-29"));
        assert_eq!(previous_day("2027-01-01").as_deref(), Some("2026-12-31"));
        assert_eq!(previous_day("junk"), None);
    }

    #[test]
    fn missed_days_are_caught_up_oldest_first() {
        assert_eq!(days_to_send("2026-11-29", "2026-11-30"), Vec::<String>::new(), "yesterday already sent");
        assert_eq!(days_to_send("2026-11-27", "2026-11-30"), vec!["2026-11-28", "2026-11-29"]);
        assert_eq!(days_to_send("2026-02-27", "2026-03-02"), vec!["2026-02-28", "2026-03-01"]);
        let first = days_to_send("", "2026-11-30");
        assert_eq!(first.len(), CATCH_UP_DAYS, "never sent: the last two weeks");
        assert_eq!(first.last().map(String::as_str), Some("2026-11-29"));
    }

    #[test]
    fn gzip_round_trips() {
        use std::io::Read;
        let gz = gzip(b"hello log");
        assert_eq!(&gz[..2], &[0x1f, 0x8b]);
        let mut out = String::new();
        flate2::read::GzDecoder::new(&gz[..]).read_to_string(&mut out).unwrap();
        assert_eq!(out, "hello log");
    }
}
