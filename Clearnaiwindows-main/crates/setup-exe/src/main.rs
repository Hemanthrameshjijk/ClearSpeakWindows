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
//! Uninstall: the MSI installs this same exe, with nothing attached, as `clearspeak-uninstall.exe`, and its Apps &
//! Features entry runs `clearspeak-uninstall.exe /uninstall`. Removing ClearSpeak from Settings then also asks for the
//! rights first and repairs TEMP access (the same error 2503 otherwise happens on uninstall). It copies itself to
//! `%ProgramData%\ClearSpeak\setup\` and runs from there (a running file in Program Files could not be removed), finds
//! the installed ClearSpeak by the MSI's upgrade code and runs `msiexec /x <product> /L*v ...\uninstall-<time>.log`.
//!
//! Attached payload layout: `<exe><msi bytes><u64 LE length of the msi><8 bytes MAGIC>`.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use setup_exe::{after_program, is_quiet, payload_from_tail, stamp, without_uninstall_flag, UNINSTALL_FLAG, UPGRADE_CODE};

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

/// Runs msiexec with this command line (it parses its own: one string, so passed arguments go through unchanged).
fn msiexec(line: &str) -> std::io::Result<i32> {
    let mut cmd = std::process::Command::new("msiexec.exe");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.raw_arg(line);
    }
    #[cfg(not(windows))]
    cmd.args(line.split_whitespace());
    Ok(cmd.status()?.code().unwrap_or(1))
}

fn log_path(kind: &str) -> PathBuf {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    program_data().join(format!("{kind}-{}.log", stamp(now)))
}

/// What the person sees after msiexec ends (nothing on success or when they cancelled).
fn report(code: i32, log: &Path, what: &str, done: &str, say: &dyn Fn(&str, bool)) {
    match code {
        0 | 1602 => {}
        3010 => say(&format!("{done} Restart the PC to finish."), false),
        _ => {
            let why = log_reason(log).map(|r| format!("\n\n{r}")).unwrap_or_default();
            say(&format!("ClearSpeak {what} did not finish (code {code}).{why}\n\nSend this log file to support:\n{}", log.display()), true);
        }
    }
}

/// The product codes of the ClearSpeak MSIs installed on this PC (normally one).
#[cfg(windows)]
fn installed_products() -> Vec<String> {
    #[link(name = "msi")]
    extern "system" {
        fn MsiEnumRelatedProductsW(upgrade_code: *const u16, reserved: u32, index: u32, product: *mut u16) -> u32;
    }
    let code: Vec<u16> = UPGRADE_CODE.encode_utf16().chain(std::iter::once(0)).collect();
    let mut found = Vec::new();
    for index in 0..16 {
        let mut buf = [0u16; 39];
        // SAFETY: a NUL-terminated GUID string and a 39-character buffer, the size the API requires.
        let r = unsafe { MsiEnumRelatedProductsW(code.as_ptr(), 0, index, buf.as_mut_ptr()) };
        if r != 0 {
            break;
        }
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        found.push(String::from_utf16_lossy(&buf[..n]));
    }
    found
}

#[cfg(not(windows))]
fn installed_products() -> Vec<String> {
    Vec::new()
}

/// Deletes this copy a few seconds after it exits (a running exe cannot delete itself).
fn delete_me_later(me: &Path) {
    let mut c = std::process::Command::new("cmd.exe");
    let line = format!("/d /c ping -n 4 127.0.0.1 >nul & del /f /q \"{}\" & rmdir \"{}\"", me.display(), me.parent().unwrap_or(me).display());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.raw_arg(line).creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    c.arg(line);
    let _ = c.spawn();
}

fn same_file(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
}

fn uninstall(me: &Path, rest: &str, say: &dyn Fn(&str, bool)) -> i32 {
    let work = program_data().join("setup");
    let runner = work.join("clearspeak-uninstall.exe");
    if !same_file(me, &runner) {
        // Started from the ClearSpeak folder: run a copy outside it, so Windows Installer can remove this file.
        let started = std::fs::create_dir_all(&work)
            .and_then(|_| std::fs::copy(me, &runner))
            .and_then(|_| {
                let mut c = std::process::Command::new(&runner);
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    c.raw_arg(format!("{UNINSTALL_FLAG} {rest}"));
                }
                #[cfg(not(windows))]
                c.arg(UNINSTALL_FLAG);
                c.spawn()
            });
        if started.is_ok() {
            return 0;
        }
        // Could not copy (disk, rights): uninstall from here; Windows then removes this file at the next restart.
    }
    if !first_instance() {
        return 0;
    }
    repair_temp_access();
    let products = installed_products();
    let mut code = 0;
    if products.is_empty() {
        say("ClearSpeak is not installed on this PC.", false);
    }
    for product in &products {
        let log = log_path("uninstall");
        code = match msiexec(&format!("/x {product} /L*v \"{}\" {rest}", log.display())) {
            Ok(c) => c,
            Err(e) => {
                say(&format!("Could not start Windows Installer: {e}"), true);
                1
            }
        };
        report(code, &log, "uninstall", "ClearSpeak is removed.", say);
        if code != 0 && code != 3010 {
            break;
        }
    }
    if same_file(me, &runner) {
        delete_me_later(me);
    }
    code
}

fn main() {
    let args = passed_arguments();
    let quiet = is_quiet(&args);
    let say = |text: &str, error: bool| {
        if !quiet {
            message(text, error);
        }
    };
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
    let payload = find_payload(&mut src).ok().flatten();
    // `/uninstall`, or the exe with nothing attached (clearspeak-uninstall.exe started by hand): remove ClearSpeak.
    if let Some(rest) = without_uninstall_flag(&args).or_else(|| payload.is_none().then(|| args.clone())) {
        drop(src);
        std::process::exit(uninstall(&me, &rest, &say));
    }
    let Some((start, len)) = payload else { unreachable!() };
    if !first_instance() {
        return;
    }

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

    let log = log_path("install");
    let code = match msiexec(&format!("/i \"{}\" /L*v \"{}\" {}", msi.display(), log.display(), args)) {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_file(&msi);
            say(&format!("Setup could not start Windows Installer: {e}"), true);
            std::process::exit(1);
        }
    };
    let _ = std::fs::remove_file(&msi);
    let _ = std::fs::remove_dir(&work);
    report(code, &log, "setup", "ClearSpeak is installed.", &say);
    std::process::exit(code);
}
