// Embeds the app icon into clearspeakrt.exe so Explorer, the taskbar and the installer shortcuts show the ClearSpeak logo.
// Windows targets only; a failure to embed is a warning, never a build error.
fn main() {
    println!("cargo:rerun-if-changed=assets/clearspeak.ico");
    // Which source the build came from, for the log's start-up header ("unknown" outside a git checkout).
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let mut commit = git(&["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "unknown".into());
    // Built from changes not committed yet: say so, so a build is never mistaken for the commit it started from.
    if git(&["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty()) {
        commit.push_str("-dirty");
    }
    println!("cargo:rustc-env=CLEARSPEAK_GIT_COMMIT={commit}");
    // The real paths, also in a git worktree (where .git is a file pointing elsewhere).
    for name in ["HEAD", "logs/HEAD", "index"] {
        if let Some(p) = git(&["rev-parse", "--path-format=absolute", "--git-path", name]) {
            println!("cargo:rerun-if-changed={p}");
        }
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/clearspeak.ico");
        res.set("ProductName", "ClearSpeak");
        res.set("FileDescription", "ClearSpeak");
        if let Err(e) = res.compile() {
            println!("cargo:warning=could not embed the app icon: {e}");
        }
    }
}
