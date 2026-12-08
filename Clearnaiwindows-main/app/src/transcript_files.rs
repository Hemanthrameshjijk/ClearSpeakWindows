//! Saved transcripts on disk (`%LOCALAPPDATA%\ClearSpeak\transcripts`): keep-for-N-days cleanup and "Delete all".
//! Only files the app itself writes there are touched (call files, their JSON copies, older per-session files and
//! exports); anything else a user puts in the folder stays.

use std::path::Path;
use std::time::{Duration, SystemTime};

/// The keep choices offered in the Transcript tab (days; 0 = keep forever) and their names.
pub const KEEP_DAYS: [u32; 4] = [7, 30, 90, 0];
pub const KEEP_NAMES: [&str; 4] = ["7 days", "30 days", "90 days", "Forever"];
/// Default for new and older settings files.
pub const DEFAULT_KEEP_DAYS: u32 = 30;

pub fn keep_name(days: u32) -> &'static str {
    KEEP_DAYS.iter().position(|&d| d == days).map_or(KEEP_NAMES[1], |i| KEEP_NAMES[i])
}

pub fn keep_days(name: &str) -> u32 {
    KEEP_NAMES.iter().position(|&n| n == name).map_or(DEFAULT_KEEP_DAYS, |i| KEEP_DAYS[i])
}

/// A file the app wrote: `<date>_call*.txt|jsonl|wav|form.json` (a call's transcript, recording and CRM form),
/// `transcript-<n>.txt` (older per-session files) or `transcript-export-<n>.txt`.
pub fn is_transcript_file(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    if n.ends_with(".wav") || n.ends_with(".form.json") {
        return n.contains("_call");
    }
    let ext_ok = n.ends_with(".txt") || n.ends_with(".jsonl");
    ext_ok && (n.contains("_call") || n.starts_with("transcript-"))
}

fn transcript_files(dir: &Path) -> Vec<std::path::PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    rd.flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| is_transcript_file(&e.file_name().to_string_lossy()))
        .map(|e| e.path())
        .collect()
}

/// Deletes transcript files last changed more than `days` days before `now` (`days` 0 = keep all). Returns how many.
pub fn delete_older_than(dir: &Path, days: u32, now: SystemTime) -> usize {
    if days == 0 {
        return 0;
    }
    let max_age = Duration::from_secs(days as u64 * 86_400);
    let mut n = 0;
    for p in transcript_files(dir) {
        let old = std::fs::metadata(&p)
            .and_then(|m| m.modified())
            .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > max_age));
        if old && std::fs::remove_file(&p).is_ok() {
            n += 1;
        }
    }
    n
}

/// Deletes every transcript file it can. Returns how many were deleted and, if some could not be (open in another
/// program), the first such error; it goes on past a failure.
pub fn delete_all(dir: &Path) -> (usize, Option<String>) {
    let mut n = 0;
    let mut err = None;
    for p in transcript_files(dir) {
        match std::fs::remove_file(&p) {
            Ok(()) => n += 1,
            Err(e) => {
                err.get_or_insert_with(|| format!("could not delete {}: {e}", p.display()));
            }
        }
    }
    (n, err)
}

/// A call recording for the Call recording tab's list.
#[derive(Debug, Clone, PartialEq)]
pub struct RecentRecording {
    pub path: std::path::PathBuf,
    pub name: String,
    pub modified: SystemTime,
    /// Length from the WAV header's byte rate (0 when the header cannot be read).
    pub secs: u64,
    /// The call's CRM form: its status ("pending", "done", "failed", "unavailable", "reviewed"), None without one.
    pub form: Option<String>,
    /// The call has a `.jsonl` transcript, so its form can be filled (also for calls recorded before forms existed).
    pub has_transcript: bool,
}

/// Seconds of audio in a WAV file of `bytes` with this 44-byte `header` (PCM). 0 when it is not a WAV header. Pure.
pub fn wav_secs(header: &[u8], bytes: u64) -> u64 {
    if header.len() < 44 || &header[0..4] != b"RIFF" || &header[8..12] != b"WAVE" {
        return 0;
    }
    let rate = u32::from_le_bytes([header[28], header[29], header[30], header[31]]) as u64;
    if rate == 0 {
        return 0;
    }
    bytes.saturating_sub(44) / rate
}

/// The newest `n` call recordings (`*_call*.wav`) in `dir`, newest first.
pub fn recent_recordings(dir: &Path, n: usize) -> Vec<RecentRecording> {
    use std::io::Read;
    let mut out: Vec<RecentRecording> = transcript_files(dir)
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("wav")))
        .filter_map(|p| {
            let meta = std::fs::metadata(&p).ok()?;
            let mut header = [0u8; 44];
            let secs = std::fs::File::open(&p).and_then(|mut f| f.read_exact(&mut header)).map_or(0, |_| wav_secs(&header, meta.len()));
            Some(RecentRecording {
                name: p.file_stem()?.to_string_lossy().into_owned(),
                modified: meta.modified().ok()?,
                secs,
                form: None,
                has_transcript: false,
                path: p,
            })
        })
        .collect();
    out.sort_by(|a, b| b.modified.cmp(&a.modified));
    out.truncate(n);
    for r in &mut out {
        r.form = crate::call_form::status_of(&crate::call_form::form_path(&r.path));
        r.has_transcript = r.path.with_extension("jsonl").exists();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wav_header_gives_the_length() {
        let mut h = [0u8; 44];
        h[0..4].copy_from_slice(b"RIFF");
        h[8..12].copy_from_slice(b"WAVE");
        h[28..32].copy_from_slice(&(192_000u32).to_le_bytes()); // 48 kHz, stereo, 16-bit
        assert_eq!(wav_secs(&h, 44 + 192_000 * 65), 65);
        assert_eq!(wav_secs(&h, 10), 0);
        assert_eq!(wav_secs(&[0u8; 44], 1_000_000), 0, "not a WAV");
    }

    #[test]
    fn recent_recordings_lists_call_wavs_newest_first() {
        let dir = temp_dir("recent");
        for (i, name) in ["2026-12-01_call_a.wav", "2026-12-02_call_b.wav", "notes.wav", "2026-12-02_call_b.txt"].iter().enumerate() {
            std::fs::write(dir.join(name), vec![0u8; 10]).unwrap();
            let t = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + i as u64 * 60);
            let f = std::fs::File::options().write(true).open(dir.join(name)).unwrap();
            f.set_modified(t).unwrap();
        }
        let list = recent_recordings(&dir, 10);
        let names: Vec<&str> = list.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["2026-12-02_call_b", "2026-12-01_call_a"], "only the app's call recordings");
        assert_eq!(recent_recordings(&dir, 1).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("clearspeak-tx-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn only_the_apps_own_files_count() {
        assert!(is_transcript_file("2026-11-26_09-41-05_call.txt"));
        assert!(is_transcript_file("2026-11-26_09-41-05_call-2.jsonl"));
        assert!(is_transcript_file("transcript-1794424478.txt"));
        assert!(is_transcript_file("transcript-export-1794424478.txt"));
        assert!(is_transcript_file("2026-11-26_09-41-05_call_eyeBeam_+919876543210.wav"));
        assert!(is_transcript_file("2026-11-26_09-41-05_call_VICIdial_5551234.txt"));
        assert!(!is_transcript_file("notes.txt"));
        assert!(!is_transcript_file("ringtone.wav"));
        assert!(!is_transcript_file("transcript-1.wav"));
        assert!(!is_transcript_file("2026-11-26_09-41-05_call.docx"));
        assert!(is_transcript_file("2026-11-26_09-41-05_call_eyeBeam.form.json"), "the call's CRM form goes with it");
        assert!(!is_transcript_file("call_form.json"), "the BPO's form definition is not a call file");
    }

    #[test]
    fn keep_choices_round_trip() {
        for (d, n) in KEEP_DAYS.iter().zip(KEEP_NAMES) {
            assert_eq!(keep_name(*d), n);
            assert_eq!(keep_days(n), *d);
        }
        assert_eq!(keep_name(12), "30 days", "an odd value from a hand-edited file shows the default");
    }

    #[test]
    fn old_call_files_go_and_new_ones_and_other_files_stay() {
        let d = temp_dir("age");
        for f in ["2026-01-01_10-00-00_call.txt", "2026-01-01_10-00-00_call.jsonl", "notes.txt"] {
            std::fs::write(d.join(f), "x").unwrap();
        }
        // "now" 31 days ahead: the files are 31 days old
        let later = SystemTime::now() + Duration::from_secs(31 * 86_400);
        assert_eq!(delete_older_than(&d, 90, later), 0, "kept for 90 days");
        assert_eq!(delete_older_than(&d, 0, later), 0, "forever");
        assert_eq!(delete_older_than(&d, 30, later), 2);
        assert!(d.join("notes.txt").exists(), "a file the app did not write is never deleted");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn delete_all_removes_every_transcript_but_nothing_else() {
        let d = temp_dir("all");
        for f in ["2026-11-26_09-41-05_call.txt", "transcript-export-1.txt", "keep.me"] {
            std::fs::write(d.join(f), "x").unwrap();
        }
        assert_eq!(delete_all(&d), (2, None));
        assert!(d.join("keep.me").exists());
        assert_eq!(delete_all(&d.join("missing")), (0, None), "no folder yet is fine");
        let _ = std::fs::remove_dir_all(&d);
    }
}
