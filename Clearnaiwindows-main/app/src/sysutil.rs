//! Small OS helpers for the window: the Ctrl+Shift+M mute hotkey, "Start with Windows", process CPU %, exporting
//! files and opening a folder. Raw FFI like `gui.rs`/`main.rs` already use (no new dependency). Everything is
//! best-effort and never touches the audio path; the Windows-only parts have inert stubs elsewhere.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static HOTKEY_PRESSED: AtomicBool = AtomicBool::new(false);

/// True once per Ctrl+Shift+M press; polled from the GUI's 250 ms tick.
pub fn take_hotkey_pressed() -> bool {
    HOTKEY_PRESSED.swap(false, Ordering::Relaxed)
}

/// What Windows should launch at sign-in: the quoted engine exe path, started hidden in the background.
/// `--at-sign-in` makes the engine wait until the PC has settled (see [`CalmWait`]).
pub fn run_value(exe: &Path) -> String {
    format!("\"{}\" --background {AT_SIGN_IN_ARG}", exe.display())
}

pub const AT_SIGN_IN_ARG: &str = "--at-sign-in";

/// Started by Windows at sign-in: wait at least this long before loading anything.
pub const SIGN_IN_MIN_WAIT_S: u32 = 20;
/// ...and never longer than this, however busy the PC is.
pub const SIGN_IN_MAX_WAIT_S: u32 = 120;
/// The PC counts as settled when all apps together use less than this...
pub const CALM_CPU_PERCENT: f32 = 50.0;
/// ...for this many seconds in a row.
pub const CALM_FOR_S: u32 = 10;

/// The start-up wait at sign-in: Windows, the antivirus and the other startup apps all load at once, and ClearSpeak
/// loading its models on top of that made the whole PC slow. One `second()` call per second; `true` = start now.
#[derive(Default)]
pub struct CalmWait {
    elapsed: u32,
    calm: u32,
}

impl CalmWait {
    /// `pc_cpu`: whole-PC CPU use over the last second (`None` = unknown, counted as calm).
    pub fn second(&mut self, pc_cpu: Option<f32>) -> bool {
        self.elapsed += 1;
        if pc_cpu.is_none_or(|p| p < CALM_CPU_PERCENT) {
            self.calm += 1;
        } else {
            self.calm = 0;
        }
        self.elapsed >= SIGN_IN_MAX_WAIT_S || (self.elapsed >= SIGN_IN_MIN_WAIT_S && self.calm >= CALM_FOR_S)
    }

    pub fn elapsed(&self) -> u32 {
        self.elapsed
    }
}

/// Named event a window sets to end the sign-in wait at once (the agent opened ClearSpeak and wants it now).
#[cfg(windows)]
const START_NOW_EVENT: &str = "Local\\ClearSpeak-engine-start-now";

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn CreateEventW(attrs: *const u8, manual_reset: i32, initial: i32, name: *const u16) -> isize;
    fn OpenEventW(access: u32, inherit: i32, name: *const u16) -> isize;
    fn SetEvent(h: isize) -> i32;
    fn WaitForSingleObject(h: isize, ms: u32) -> u32;
    fn CloseHandle(h: isize) -> i32;
}

/// The engine, waiting at sign-in: sleeps up to `ms`, returns `true` early if a window asked it to start now.
#[cfg(windows)]
pub struct StartNow(isize);

#[cfg(windows)]
impl StartNow {
    pub fn create() -> Option<Self> {
        let name: Vec<u16> = START_NOW_EVENT.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: valid NUL-terminated name; the handle is closed in Drop.
        let h = unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) };
        (h != 0).then_some(Self(h))
    }

    pub fn wait(&self, ms: u32) -> bool {
        const WAIT_OBJECT_0: u32 = 0;
        // SAFETY: the handle is owned by self and still open.
        unsafe { WaitForSingleObject(self.0, ms) == WAIT_OBJECT_0 }
    }
}

#[cfg(windows)]
impl Drop for StartNow {
    fn drop(&mut self) {
        // SAFETY: closing our own handle once.
        unsafe { CloseHandle(self.0) };
    }
}

/// The window: wake an engine that is still waiting at sign-in. Does nothing if none is waiting.
#[cfg(windows)]
pub fn signal_start_now() {
    const EVENT_MODIFY_STATE: u32 = 0x0002;
    let name: Vec<u16> = START_NOW_EVENT.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: valid NUL-terminated name; the handle is closed right after use.
    unsafe {
        let h = OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr());
        if h != 0 {
            SetEvent(h);
            CloseHandle(h);
        }
    }
}

#[cfg(not(windows))]
pub fn signal_start_now() {}

/// Ends this process at once. A normal exit runs DLL detach for onnxruntime and the audio libraries, which was
/// observed to spin and hang ("Not responding" in the background), and dropping the audio engine joins threads that
/// can be stuck on an invalid device; TerminateProcess ends the process immediately.
pub fn terminate_process() -> ! {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentProcess() -> isize;
            fn TerminateProcess(h: isize, code: u32) -> i32;
        }
        unsafe { TerminateProcess(GetCurrentProcess(), 0) };
    }
    std::process::exit(0);
}

/// Process CPU use as a percentage of the whole machine (all cores), from CPU time and wall time over one interval,
/// both in 100 ns units.
pub fn cpu_percent(delta_cpu_100ns: u64, delta_wall_100ns: u64, cores: usize) -> f32 {
    if delta_wall_100ns == 0 || cores == 0 {
        return 0.0;
    }
    (delta_cpu_100ns as f64 / delta_wall_100ns as f64 / cores as f64 * 100.0).clamp(0.0, 100.0) as f32
}

pub struct CpuSampler {
    last_cpu: u64,
    last_wall: Instant,
    cores: usize,
}

impl CpuSampler {
    pub fn new() -> Self {
        Self {
            last_cpu: process_cpu_time_100ns().unwrap_or(0),
            last_wall: Instant::now(),
            cores: std::thread::available_parallelism().map_or(1, |n| n.get()),
        }
    }

    /// `Some(percent)` at most once a second (shorter intervals are too noisy), else `None`.
    pub fn sample(&mut self) -> Option<f32> {
        let wall = self.last_wall.elapsed();
        if wall < Duration::from_secs(1) {
            return None;
        }
        let cpu = process_cpu_time_100ns()?;
        let pct = cpu_percent(cpu.saturating_sub(self.last_cpu), (wall.as_nanos() / 100) as u64, self.cores);
        self.last_cpu = cpu;
        self.last_wall = Instant::now();
        Some(pct)
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Where exported files go: the Desktop, else Downloads, else `fallback`.
pub fn export_dir(fallback: &Path) -> PathBuf {
    if let Some(home) = std::env::var_os("USERPROFILE") {
        for sub in ["Desktop", "Downloads"] {
            let p = PathBuf::from(&home).join(sub);
            if p.is_dir() {
                return p;
            }
        }
    }
    fallback.to_path_buf()
}

/// Copies `src` (the app log) to `<dir>\ClearSpeak-log-<unix>.txt` and returns the new path.
pub fn export_log(src: &Path, dir: &Path) -> Result<PathBuf, String> {
    if !src.is_file() {
        return Err(format!("no log file yet at {}", src.display()));
    }
    let dest = dir.join(format!("ClearSpeak-log-{}.txt", unix_now()));
    std::fs::copy(src, &dest).map_err(|e| format!("could not copy the log to {}: {e}", dest.display()))?;
    Ok(dest)
}

/// Writes `text` to `<dir>\transcript-export-<unix>.txt` (creating `dir`) and returns the path.
pub fn export_text(dir: &Path, text: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    let dest = dir.join(format!("transcript-export-{}.txt", unix_now()));
    std::fs::write(&dest, text).map_err(|e| format!("could not write {}: {e}", dest.display()))?;
    Ok(dest)
}

#[cfg(windows)]
pub fn open_folder(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    std::process::Command::new("explorer.exe")
        .arg(dir)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("could not open {}: {e}", dir.display()))
}

#[cfg(not(windows))]
pub fn open_folder(_dir: &Path) -> Result<(), String> {
    Err("opening a folder is only supported on Windows".to_string())
}

/// Opens a file with its default program (a call recording: the PC's media player).
#[cfg(windows)]
pub fn open_file(file: &Path) -> Result<(), String> {
    if !file.is_file() {
        return Err(format!("{} is no longer there", file.display()));
    }
    std::process::Command::new("explorer.exe").arg(file).spawn().map(|_| ()).map_err(|e| format!("could not open {}: {e}", file.display()))
}

#[cfg(not(windows))]
pub fn open_file(_file: &Path) -> Result<(), String> {
    Err("opening a file is only supported on Windows".to_string())
}

/// Opens the file's folder with the file selected.
#[cfg(windows)]
pub fn show_in_folder(file: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    if !file.is_file() {
        return Err(format!("{} is no longer there", file.display()));
    }
    // explorer wants `/select,"<path>"` as one argument, quoted as it is.
    std::process::Command::new("explorer.exe")
        .raw_arg(format!("/select,\"{}\"", file.display()))
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("could not open {}: {e}", file.display()))
}

#[cfg(not(windows))]
pub fn show_in_folder(_file: &Path) -> Result<(), String> {
    Err("opening a folder is only supported on Windows".to_string())
}

/// Opens a web page in the default browser (Windows `explorer.exe <url>`).
#[cfg(windows)]
pub fn open_url(url: &str) -> Result<(), String> {
    std::process::Command::new("explorer.exe")
        .arg(url)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("could not open {url}: {e}"))
}

#[cfg(not(windows))]
pub fn open_url(_url: &str) -> Result<(), String> {
    Err("opening a web page is only supported on Windows".to_string())
}

/// Below-normal priority for the calling thread: background work (file writing) must never compete with the audio
/// threads for a core.
#[cfg(windows)]
pub fn lower_current_thread_priority() {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThread() -> isize;
        fn SetThreadPriority(h: isize, p: i32) -> i32;
    }
    const THREAD_PRIORITY_BELOW_NORMAL: i32 = -1;
    // SAFETY: the pseudo-handle of the current thread needs no closing.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
}

#[cfg(not(windows))]
pub fn lower_current_thread_priority() {}

#[cfg(windows)]
mod win {
    use super::HOTKEY_PRESSED;
    use std::sync::atomic::Ordering;

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: isize,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        pt_x: i32,
        pt_y: i32,
    }

    #[link(name = "user32")]
    extern "system" {
        fn RegisterHotKey(hwnd: isize, id: i32, modifiers: u32, vk: u32) -> i32;
        fn GetMessageW(msg: *mut Msg, hwnd: isize, min: u32, max: u32) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessTimes(h: isize, creation: *mut FileTime, exit: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
        fn GetSystemTimes(idle: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
        fn GetSystemPowerStatus(status: *mut PowerStatus) -> i32;
    }

    #[repr(C)]
    #[derive(Default)]
    struct PowerStatus {
        ac_line: u8,
        battery_flag: u8,
        battery_percent: u8,
        system_status: u8,
        battery_life_secs: u32,
        battery_full_secs: u32,
    }

    /// Whole-PC CPU times (idle, kernel incl. idle, user), 100 ns units.
    pub fn system_cpu_times_100ns() -> Option<(u64, u64, u64)> {
        let mut i = FileTime { low: 0, high: 0 };
        let mut k = FileTime { low: 0, high: 0 };
        let mut u = FileTime { low: 0, high: 0 };
        if unsafe { GetSystemTimes(&mut i, &mut k, &mut u) } == 0 {
            return None;
        }
        let join = |t: &FileTime| ((t.high as u64) << 32) | t.low as u64;
        Some((join(&i), join(&k), join(&u)))
    }

    /// Power source and battery saver, for the health log.
    pub fn power_line() -> String {
        let mut p = PowerStatus::default();
        if unsafe { GetSystemPowerStatus(&mut p) } == 0 {
            return "power unknown".into();
        }
        super::power_text(p.ac_line, p.battery_percent, p.system_status & 1 == 1)
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(hkey: isize, sub_key: *const u16, options: u32, sam: u32, out: *mut isize) -> i32;
        fn RegSetValueExW(hkey: isize, name: *const u16, reserved: u32, ty: u32, data: *const u8, len: u32) -> i32;
        fn RegDeleteValueW(hkey: isize, name: *const u16) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn start_mute_hotkey() {
        const MOD_CONTROL: u32 = 0x0002;
        const MOD_SHIFT: u32 = 0x0004;
        const MOD_NOREPEAT: u32 = 0x4000;
        const WM_HOTKEY: u32 = 0x0312;
        let spawned = std::thread::Builder::new().name("clearspeak-hotkey".into()).spawn(|| unsafe {
            // Registered on this thread, so the WM_HOTKEY message arrives in this thread's own queue.
            if RegisterHotKey(0, 1, MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT, b'M' as u32) == 0 {
                crate::log_error!("[clearspeakrt] could not register the Ctrl+Shift+M mute hotkey (another app may own it)");
                return;
            }
            let mut msg: Msg = std::mem::zeroed();
            while GetMessageW(&mut msg, 0, 0, 0) > 0 {
                if msg.message == WM_HOTKEY {
                    HOTKEY_PRESSED.store(true, Ordering::Relaxed);
                }
            }
        });
        if let Err(e) = spawned {
            crate::log_error!("[clearspeakrt] could not start the hotkey thread: {e}");
        }
    }

    pub fn process_cpu_time_100ns() -> Option<u64> {
        let mut c = FileTime { low: 0, high: 0 };
        let mut e = FileTime { low: 0, high: 0 };
        let mut k = FileTime { low: 0, high: 0 };
        let mut u = FileTime { low: 0, high: 0 };
        let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
        if ok == 0 {
            return None;
        }
        let join = |t: &FileTime| ((t.high as u64) << 32) | t.low as u64;
        Some(join(&k) + join(&u))
    }

    pub fn set_autostart(enable: bool) -> Result<(), String> {
        const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
        const KEY_SET_VALUE: u32 = 0x0002;
        const REG_SZ: u32 = 1;
        const ERROR_FILE_NOT_FOUND: i32 = 2;
        let sub = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
        let name = wide("ClearSpeak");
        let mut key: isize = 0;
        let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub.as_ptr(), 0, KEY_SET_VALUE, &mut key) };
        if rc != 0 {
            return Err(format!("could not open the Windows startup registry key (error {rc})"));
        }
        let result = if enable {
            match std::env::current_exe() {
                Ok(exe) => {
                    let value = wide(&super::run_value(&exe));
                    let rc = unsafe { RegSetValueExW(key, name.as_ptr(), 0, REG_SZ, value.as_ptr() as *const u8, (value.len() * 2) as u32) };
                    if rc == 0 { Ok(()) } else { Err(format!("could not register ClearSpeak to start with Windows (error {rc})")) }
                }
                Err(e) => Err(format!("could not find the ClearSpeak exe path: {e}")),
            }
        } else {
            let rc = unsafe { RegDeleteValueW(key, name.as_ptr()) };
            if rc == 0 || rc == ERROR_FILE_NOT_FOUND { Ok(()) } else { Err(format!("could not remove ClearSpeak from Windows startup (error {rc})")) }
        };
        // The value from before the rename would start the old exe, which the update removed: always delete it.
        let old = wide("ClearNAI");
        unsafe { RegDeleteValueW(key, old.as_ptr()) };
        unsafe { RegCloseKey(key) };
        result
    }
}

#[cfg(windows)]
pub use win::{power_line, process_cpu_time_100ns, set_autostart, start_mute_hotkey, system_cpu_times_100ns};

#[cfg(not(windows))]
pub fn system_cpu_times_100ns() -> Option<(u64, u64, u64)> {
    None
}

#[cfg(not(windows))]
pub fn power_line() -> String {
    "power unknown".into()
}

/// "plugged in" / "on battery 43%", plus "battery saver ON" (Windows slows apps down in battery saver).
pub fn power_text(ac_line: u8, battery_percent: u8, saver: bool) -> String {
    let mut s = match ac_line {
        1 => "plugged in".to_string(),
        0 if battery_percent <= 100 => format!("on battery {battery_percent}%"),
        0 => "on battery".to_string(),
        _ => "power source unknown".to_string(),
    };
    if saver {
        s.push_str(", battery saver ON");
    }
    s
}

/// Whole-PC CPU use (all apps) between two `system_cpu_times_100ns` readings, percent.
pub fn system_cpu_percent(before: (u64, u64, u64), after: (u64, u64, u64)) -> Option<f32> {
    let idle = after.0.checked_sub(before.0)?;
    let total = after.1.checked_sub(before.1)? + after.2.checked_sub(before.2)?;
    (total > 0).then(|| ((1.0 - idle as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32)
}

#[cfg(not(windows))]
pub fn start_mute_hotkey() {}

#[cfg(not(windows))]
pub fn process_cpu_time_100ns() -> Option<u64> {
    None
}

#[cfg(not(windows))]
pub fn set_autostart(_enable: bool) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod power_tests {
    use super::*;

    #[test]
    fn power_and_system_cpu_text() {
        assert_eq!(power_text(1, 255, false), "plugged in");
        assert_eq!(power_text(0, 43, true), "on battery 43%, battery saver ON");
        assert_eq!(system_cpu_percent((100, 400, 100), (175, 500, 200)), Some(62.5));
        assert_eq!(system_cpu_percent((100, 400, 100), (100, 400, 100)), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_value_quotes_the_exe_path() {
        let v = run_value(Path::new(r"C:\Users\Dev eloper\AppData\Local\ClearSpeak\clearspeakrt.exe"));
        assert!(v.starts_with('"') && v.ends_with("\" --background --at-sign-in"));
        assert!(v.contains("Dev eloper"));
        assert!(v.contains("clearspeakrt.exe"));
    }

    #[test]
    fn sign_in_wait_needs_the_minimum_then_a_calm_stretch_and_has_a_cap() {
        // A quiet PC: starts right at the minimum wait.
        let mut w = CalmWait::default();
        let started = (1..=SIGN_IN_MAX_WAIT_S).find(|_| w.second(Some(10.0)));
        assert_eq!(started, Some(SIGN_IN_MIN_WAIT_S));

        // Busy for 40 s, then calm: starts after CALM_FOR_S calm seconds.
        let mut w = CalmWait::default();
        let started = (1..=SIGN_IN_MAX_WAIT_S).find(|&s| w.second(Some(if s <= 40 { 95.0 } else { 20.0 })));
        assert_eq!(started, Some(40 + CALM_FOR_S));

        // A calm second in the middle of a busy stretch resets the count.
        let mut w = CalmWait::default();
        let started = (1..=SIGN_IN_MAX_WAIT_S).find(|&s| w.second(Some(if s <= 30 || s == 35 { 90.0 } else { 20.0 })));
        assert_eq!(started, Some(35 + CALM_FOR_S));

        // Never calm: starts at the cap anyway.
        let mut w = CalmWait::default();
        let started = (1..=SIGN_IN_MAX_WAIT_S + 5).find(|_| w.second(Some(100.0)));
        assert_eq!(started, Some(SIGN_IN_MAX_WAIT_S));

        // CPU unknown counts as calm.
        let mut w = CalmWait::default();
        assert_eq!((1..=SIGN_IN_MAX_WAIT_S).find(|_| w.second(None)), Some(SIGN_IN_MIN_WAIT_S));
    }

    #[test]
    fn cpu_percent_is_a_share_of_all_cores() {
        // 1 s of CPU in 1 s of wall time on 4 cores = 25 %.
        assert!((cpu_percent(10_000_000, 10_000_000, 4) - 25.0).abs() < 0.01);
        // 4 s of CPU in 1 s of wall time on 4 cores = 100 %.
        assert!((cpu_percent(40_000_000, 10_000_000, 4) - 100.0).abs() < 0.01);
        assert_eq!(cpu_percent(5, 0, 4), 0.0);
        assert_eq!(cpu_percent(5, 5, 0), 0.0);
        assert_eq!(cpu_percent(1_000_000_000, 10, 1), 100.0);
    }

    #[test]
    fn exports_write_and_copy_files() {
        let dir = std::env::temp_dir().join(format!("clearspeak-sysutil-test-{}", unix_now()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("clearspeak.log");
        assert!(export_log(&log, &dir).is_err());
        std::fs::write(&log, "hello").unwrap();
        let copied = export_log(&log, &dir).unwrap();
        assert_eq!(std::fs::read_to_string(copied).unwrap(), "hello");
        let t = export_text(&dir.join("transcripts"), "[00:01] hi\n").unwrap();
        assert_eq!(std::fs::read_to_string(t).unwrap(), "[00:01] hi\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
