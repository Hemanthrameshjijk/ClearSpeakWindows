//! ClearSpeak-Setup.exe: one file for agents, the MSI inside it.
//!
//! Started from Explorer, a per-machine MSI runs its setup screens without administrator rights and asks for them only
//! at Install; on some PCs Windows Installer then fails near the end with error 2503 (or 2502). This exe:
//!
//! 1. has a `requireAdministrator` manifest, so Windows asks for the rights before anything runs;
//! 2. gives SYSTEM and Administrators back full access to the Windows and user TEMP folders (the other usual cause of
//!    2502/2503; only adds access);
//! 3. writes the MSI attached to its own end (see `make-setup-exe.ps1`) to `%ProgramData%\ClearSpeak\setup\`;
//! 4. runs `msiexec /i <msi> /L*v %ProgramData%\ClearSpeak\install-<time>.log <arguments given to this exe>`, so the
//!    normal setup screens show (or `/qn SERVER=... ENROLL=...` for a silent install), and returns msiexec's exit code;
//! 5. on a failure shows where the log is; then deletes the unpacked MSI.
//!
//! It adds no entry of its own to Apps & Features (the MSI's "ClearSpeak" is the only one, as before).
//!
//! Attached payload layout: `<exe><msi bytes><u64 LE length of the msi><8 bytes MAGIC>`.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use setup_exe::{after_program, is_quiet, payload_from_tail, stamp};

/// Where the attached MSI is in this file: (offset, length). None when nothing is attached.
fn find_payload(file: &mut File) -> std::io::Result<Option<(u64, u64)>> {
    let size = file.seek(SeekFrom::End(0))?;
    if size < 16 {
        return Ok(None);
    }
    file.seek(SeekFrom::End(-16))?;
    let mut tail = [0u8; 16];
    file.read_exact(&mut tail)?;
    Ok(payload_from_tail(size, &tail))
}

fn copy_payload(src: &mut File, start: u64, len: u64, to: &Path) -> std::io::Result<()> {
    src.seek(SeekFrom::Start(start))?;
    let mut out = std::io::BufWriter::with_capacity(1 << 20, File::create(to)?);
    std::io::copy(&mut src.take(len), &mut out)?;
    out.flush()?;
    Ok(())
}

fn program_data() -> PathBuf {
    PathBuf::from(std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into())).join("ClearSpeak")
}

/// The command line after the program name, as typed (passed on to msiexec unchanged).
#[cfg(windows)]
fn passed_arguments() -> String {
    extern "system" {
        fn GetCommandLineW() -> *const u16;
    }
    // SAFETY: GetCommandLineW returns this process's NUL-terminated command line, valid for its lifetime.
    let line = unsafe {
        let p = GetCommandLineW();
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
    };
    after_program(&line).to_string()
}

#[cfg(not(windows))]
fn passed_arguments() -> String {
    std::env::args().skip(1).collect::<Vec<_>>().join(" ")
}

#[cfg(windows)]
fn message(text: &str, error: bool) {
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(hwnd: isize, text: *const u16, caption: *const u16, kind: u32) -> i32;
    }
    let w = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (t, c) = (w(text), w("ClearSpeak Setup"));
    const MB_ICONERROR: u32 = 0x10;
    const MB_ICONINFORMATION: u32 = 0x40;
    const MB_SETFOREGROUND: u32 = 0x10000;
    // SAFETY: both strings are NUL-terminated UTF-16 that live across the call.
    unsafe {
        MessageBoxW(0, t.as_ptr(), c.as_ptr(), MB_SETFOREGROUND | if error { MB_ICONERROR } else { MB_ICONINFORMATION });
    }
}

#[cfg(not(windows))]
fn message(text: &str, _error: bool) {
    eprintln!("{text}");
}

/// Only one setup at a time (a second double-click while the MSI is being unpacked does nothing).
#[cfg(windows)]
fn first_instance() -> bool {
    extern "system" {
        fn CreateMutexW(attrs: *const u8, owner: i32, name: *const u16) -> isize;
        fn GetLastError() -> u32;
    }
    const ERROR_ALREADY_EXISTS: u32 = 183;
    let name: Vec<u16> = "Global\\ClearSpeak-Setup".encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: a NUL-terminated name; the handle is kept open (leaked) for the life of the process on purpose.
    unsafe {
        let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        h != 0 && GetLastError() != ERROR_ALREADY_EXISTS
    }
}

#[cfg(not(windows))]
fn first_instance() -> bool {
    true
}

fn run_hidden(program: &str, args: &[&str]) {
    let mut c = std::process::Command::new(program);
    c.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = c.status();
}

/// Gives SYSTEM and Administrators full, inherited access to the TEMP folders Windows Installer uses.
fn repair_temp_access() {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(w) = std::env::var_os("windir") {
        dirs.push(PathBuf::from(w).join("Temp"));
    }
    dirs.push(std::env::temp_dir());
    dirs.dedup();
    for d in dirs.iter().filter(|d| d.is_dir()) {
        let d = d.to_string_lossy();
        run_hidden("icacls.exe", &[&d, "/grant", "*S-1-5-18:(OI)(CI)F", "*S-1-5-32-544:(OI)(CI)F", "/Q"]);
    }
}

/// The first line of the log that says why it failed, if one can be found (msiexec logs are UTF-16).
fn log_reason(log: &Path) -> Option<String> {
    let bytes = std::fs::read(log).ok()?;
    let text = if bytes.starts_with(&[0xFF, 0xFE]) {
        let u: Vec<u16> = bytes[2..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&u)
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    };
    text.lines()
        .find(|l| l.contains("Error ") && (l.contains("MSI (") || l.starts_with("Error")) || l.contains("returned actual error code"))
        .map(|l| l.trim().chars().take(300).collect())
}

fn main() {
    let args = passed_arguments();
    let quiet = is_quiet(&args);
    let say = |text: &str, error: bool| {
        if !quiet {
            message(text, error);
        }
    };
    if !first_instance() {
        return;
    }
    let me = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            say(&format!("Setup could not find itself: {e}"), true);
            std::process::exit(1);
        }
    };
    let mut src = match File::open(&me) {
        Ok(f) => f,
        Err(e) => {
            say(&format!("Setup could not read itself: {e}"), true);
            std::process::exit(1);
        }
    };
    let Ok(Some((start, len))) = find_payload(&mut src) else {
        say("This setup file is incomplete (no ClearSpeak installer inside). Download it again.", true);
        std::process::exit(1);
    };

    repair_temp_access();

    let base = program_data();
    let work = base.join("setup");
    let stem = me.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "ClearSpeak-Setup".into());
    let msi = work.join(format!("{stem}.msi"));
    if let Err(e) = std::fs::create_dir_all(&work).and_then(|_| copy_payload(&mut src, start, len, &msi)) {
        let _ = std::fs::remove_file(&msi);
        say(&format!("Setup could not unpack the installer to {}:\n{e}\n\nCheck that the disk has space.", work.display()), true);
        std::process::exit(1);
    }
    drop(src);

    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let log = base.join(format!("install-{}.log", stamp(now)));
    // msiexec parses its own command line: build it as one string so the arguments given to this exe pass unchanged.
    let line = format!("/i \"{}\" /L*v \"{}\" {}", msi.display(), log.display(), args);
    let mut cmd = std::process::Command::new("msiexec.exe");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.raw_arg(&line);
    }
    #[cfg(not(windows))]
    cmd.args(line.split_whitespace());
    let code = match cmd.status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            let _ = std::fs::remove_file(&msi);
            say(&format!("Setup could not start Windows Installer: {e}"), true);
            std::process::exit(1);
        }
    };
    let _ = std::fs::remove_file(&msi);
    let _ = std::fs::remove_dir(&work);
    match code {
        0 | 1602 => {}
        3010 => say("ClearSpeak is installed. Restart the PC to finish.", false),
        _ => {
            let why = log_reason(&log).map(|r| format!("\n\n{r}")).unwrap_or_default();
            say(
                &format!("ClearSpeak setup did not finish (code {code}).{why}\n\nSend this log file to support:\n{}", log.display()),
                true,
            );
        }
    }
    std::process::exit(code);
}

