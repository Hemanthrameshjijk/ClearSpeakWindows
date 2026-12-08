//! Live status and commands: `POST /v2/agent/heartbeat` every 30 s with what the engine knows now. The answer may
//! say there is a newer policy, carry commands (each run once, by id, and reported to `/v2/agent/command-result`) and
//! name an update.

use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

const EVERY: Duration = Duration::from_secs(30);
/// A server without this API answers 404: ask again much later.
const NOT_THERE: Duration = Duration::from_secs(600);
const SEEN_FILE: &str = "commands_seen.json";
const SEEN_KEEP: usize = 200;

/// The app using the microphone in the current call ("" when none), set by the engine's tick thread.
static CALL_APP: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

pub fn set_call_app(app: &str) {
    if let Ok(mut a) = CALL_APP.lock() {
        if *a != app {
            *a = app.to_string();
        }
    }
}

pub fn call_app() -> String {
    CALL_APP.lock().map(|a| a.clone()).unwrap_or_default()
}

/// What the engine reports in a heartbeat.
#[derive(Debug, Clone, Default)]
pub struct EngineState {
    pub in_call: bool,
    pub call_app: String,
    pub nc: bool,
    pub bvc: bool,
    pub accent: bool,
    pub accent_voice: String,
    /// Something the engine knows is broken (incompatible PC, no virtual microphone, accent or background-voice model
    /// stopped), in a few words; `None` when all is well.
    pub problem: Option<String>,
    /// The microphone path is switched on, and how many frames it has processed (a count that stops = no microphone).
    pub mic_on: bool,
    pub mic_frames: u64,
    /// The CPU-saving step (0 = none).
    pub lowend_step: u8,
    /// The speaker side (what the agent hears).
    pub speaker: SpeakerState,
}

/// The speaker side for the Admin Server: whether the caller's sound is being cleaned and played now (`on`), where it
/// comes from, and each caller-side switch.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpeakerState {
    pub on: bool,
    pub source: String,
    pub nc: bool,
    pub bvc: bool,
    pub bvc_model: String,
    pub studio: bool,
    pub echo: bool,
    pub shock: bool,
}

/// The heartbeat's `state`: `error` when something is broken, `attention` when the agent has something to do or the
/// PC is struggling (a required pre-shift check not done, CPU-saving step above 0), else `in_call` or `ok`. Pure.
pub fn state_word(s: &EngineState, mic_stalled: bool, preshift_due: bool) -> &'static str {
    if s.problem.is_some() || mic_stalled {
        "error"
    } else if preshift_due || s.lowend_step > 0 {
        "attention"
    } else if s.in_call {
        "in_call"
    } else {
        "ok"
    }
}

/// The reason behind an `error` or `attention` state, in a few words for the admin (the Admin Server adds the fix).
/// Pure.
pub fn problem_text(s: &EngineState, mic_stalled: bool, preshift_due: bool) -> Option<String> {
    match (&s.problem, mic_stalled) {
        (Some(p), _) => Some(p.clone()),
        (None, true) => Some("the microphone sends no sound (unplugged, muted in Windows, or blocked by privacy settings)".into()),
        (None, false) if preshift_due => Some("the pre-shift check your admin asks for is not done yet".into()),
        (None, false) if s.lowend_step > 0 => Some(format!("the PC is struggling: ClearSpeak is saving CPU (step {})", s.lowend_step)),
        (None, false) => None,
    }
}

/// The microphone is on but processed nothing since the last heartbeat (missing or stopped device). Pure.
pub fn mic_stalled(s: &EngineState, frames_before: Option<u64>) -> bool {
    s.mic_on && frames_before.is_some_and(|f| f == s.mic_frames)
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Command {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub args: Value,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct UpdateInfo {
    pub version: String,
    pub sha256: String,
    pub size: u64,
    #[serde(default)]
    pub notes: String,
    /// "msi" or "exe" (older servers: "exe").
    #[serde(default)]
    pub kind: String,
    /// The release note signed by the server, for the SYSTEM updater (`crate::updater`).
    #[serde(default)]
    pub manifest: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
pub struct Reply {
    #[serde(default)]
    pub server_time: u64,
    #[serde(default)]
    pub policy_ver: u64,
    #[serde(default)]
    pub commands: Vec<Command>,
    #[serde(default)]
    pub update: Option<UpdateInfo>,
    /// Whether this PC may still use ClearSpeak (an older server sends nothing: allowed).
    #[serde(default)]
    pub access: Option<Access>,
    /// How soon to send the next heartbeat, in seconds (an older server sends nothing: every 30 s).
    #[serde(default)]
    pub next_s: Option<u64>,
}

/// The wait the server asks for, kept between 5 s and 5 min. Pure.
pub fn next_wait(next_s: Option<u64>) -> Duration {
    next_s.map_or(EVERY, |s| Duration::from_secs(s.clamp(5, 300)))
}

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
pub struct Access {
    #[serde(default = "yes")]
    pub ok: bool,
    #[serde(default)]
    pub reason: String,
}

fn yes() -> bool {
    true
}

/// "This PC was switched off" after this many 401 answers in a row (one could be a bad moment, not a decision).
const OFF_AFTER_401: u32 = 3;
static UNAUTHORISED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The heartbeat body. Pure.
pub fn body(s: &EngineState, state: &str, policy_ver: u64, outbox: usize, license_exp: u64) -> Value {
    json!({
        "state": state,
        "in_call": s.in_call,
        "call_app": s.call_app,
        "features": {"nc": s.nc, "bvc": s.bvc, "accent": s.accent},
        "speaker": {"on": s.speaker.on, "source": s.speaker.source, "nc": s.speaker.nc, "bvc": s.speaker.bvc, "bvc_model": s.speaker.bvc_model,
                    "studio": s.speaker.studio, "echo": s.speaker.echo, "shock": s.speaker.shock},
        "accent_voice": s.accent_voice,
        "policy_ver": policy_ver,
        "outbox": outbox,
        "app_version": crate::online_license::APP_VERSION,
        "license_exp": license_exp,
    })
}

/// The commands not run yet, in order, and the new list of ids seen (newest last, at most `SEEN_KEEP`). Pure.
pub fn new_commands(cmds: &[Command], seen: &[String]) -> (Vec<Command>, Vec<String>) {
    let mut seen = seen.to_vec();
    let mut fresh = Vec::new();
    for c in cmds {
        if c.id.is_empty() || seen.contains(&c.id) {
            continue;
        }
        seen.push(c.id.clone());
        fresh.push(c.clone());
    }
    let over = seen.len().saturating_sub(SEEN_KEEP);
    seen.drain(..over);
    (fresh, seen)
}

fn load_seen() -> Vec<String> {
    super::local_file(SEEN_FILE).and_then(|p| std::fs::read_to_string(p).ok()).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save_seen(seen: &[String]) {
    if let (Some(p), Ok(t)) = (super::local_file(SEEN_FILE), serde_json::to_vec(seen)) {
        let _ = super::write_atomic(&p, &t);
    }
}

/// When the current license ends (unix s): the license's own end, else the token's expiry. 0 = unknown.
fn license_exp() -> u64 {
    let settings = crate::settings::load();
    let token = crate::license_gate::current_token(&settings, &crate::device_id::texts(), super::now_secs());
    license::online::license_end(&token)
        .or_else(|| license::token::signing_key(&token, &crate::license_key::PUBLIC_KEY).ok().map(|(_, p)| p.exp))
        .unwrap_or(0)
}

/// Runs one command. Ok = what to report as `detail`.
fn run(client: &super::client::Client, c: &Command) -> Result<String, String> {
    let arg = |k: &str| c.args.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    match c.kind.as_str() {
        "message" => {
            let text = arg("text");
            if text.trim().is_empty() {
                return Err("empty message".into());
            }
            crate::log_info!("[server] message from the admin received");
            super::show_message(text.trim());
            Ok(String::new())
        }
        "refresh_policy" => match super::policy::fetch(client) {
            Ok(Some(v)) => Ok(format!("policy version {v}")),
            Ok(None) => Err("the policy from the server could not be used".into()),
            Err(e) => Err(e.to_string()),
        },
        "collect_logs" => super::logs::collect(client, &crate::setup::app_data_dir()).map(|_| String::new()),
        "sign_out" => {
            crate::log_info!("[server] signed out by the admin");
            super::flush(client);
            super::sign_out();
            Ok(String::new())
        }
        "listen.start" => super::listen::start(&arg("session")).map(|_| String::new()),
        "fill_form" => {
            let start_ms = c.args.get("start_ms").and_then(Value::as_u64).unwrap_or(0);
            let extra = c.args.get("fields").and_then(crate::call_form::parse_fields).unwrap_or_default();
            crate::log_info!("[server] the admin asked for a call form ({} extra questions)", extra.len());
            // The admin may have just changed the questions: take the newest policy first.
            let _ = super::policy::fetch(client);
            crate::call_form::fill_for_server(&arg("call_id"), start_ms, &extra)
        }
        "listen.stop" => {
            super::listen::stop(&arg("session"));
            Ok(String::new())
        }
        other => Err(format!("unknown command {other}")),
    }
}

fn report(client: &super::client::Client, id: &str, result: &Result<String, String>) {
    let (ok, detail) = match result {
        Ok(d) => (true, d.clone()),
        Err(e) => (false, e.clone()),
    };
    if let Err(e) = client.post::<Value>("/v2/agent/command-result", &json!({"id": id, "ok": ok, "detail": detail})) {
        crate::log_info!("[server] command result not sent ({e})");
    }
}

/// One heartbeat and what its answer asks for. Returns how long to wait before the next one.
fn beat(client: &super::client::Client, state: &EngineState, frames_before: Option<u64>) -> Duration {
    let policy_ver = super::policy::current().map_or(0, |p| p.ver);
    let stalled = mic_stalled(state, frames_before);
    let preshift_due = super::live().preshift_due;
    let word = state_word(state, stalled, preshift_due);
    let mut b = body(state, word, policy_ver, super::outbox::count(), license_exp());
    if let Some(u) = super::update::report() {
        b["update"] = u;
    }
    // Why it is an error, shown under "Error" on the Admin Server's Live agents page.
    if let Some(p) = problem_text(state, stalled, preshift_due) {
        b["problem"] = json!(p);
    }
    use std::sync::atomic::Ordering::Relaxed;
    let r: Reply = match client.post("/v2/agent/heartbeat", &b) {
        Ok(r) => r,
        Err(super::client::CallError::Http(404, _)) => {
            super::conn::failed("this server has no Admin Server API");
            return NOT_THERE;
        }
        Err(super::client::CallError::Http(401, detail)) => {
            super::conn::failed(&format!("the server does not accept this PC: {detail}"));
            if UNAUTHORISED.fetch_add(1, Relaxed) + 1 >= OFF_AFTER_401 {
                UNAUTHORISED.store(0, Relaxed);
                // The server refuses this PC itself (revoked): nothing more can be sent, so only stop.
                super::switched_off(None, "Your admin switched ClearSpeak off on this PC.");
            }
            return EVERY;
        }
        Err(e) => {
            super::conn::failed(&e.to_string());
            return EVERY;
        }
    };
    UNAUTHORISED.store(0, Relaxed);
    super::conn::ok();
    if let Some(a) = r.access.as_ref().filter(|a| !a.ok) {
        let why = if a.reason.trim().is_empty() { "Your admin switched off your ClearSpeak access." } else { a.reason.trim() };
        super::switched_off(Some(client), why);
        return EVERY;
    }
    if r.policy_ver > policy_ver {
        // Fetched here at once (the admin is waiting to see it take effect); the link thread retries if this fails.
        match super::policy::fetch(client) {
            Ok(Some(v)) if v >= r.policy_ver => {}
            _ => super::link::request_policy(),
        }
    }
    let wait = next_wait(r.next_s);
    let (fresh, seen) = new_commands(&r.commands, &load_seen());
    if !fresh.is_empty() {
        // Remembered before running: a command that crashes the app is not run again at every start.
        save_seen(&seen);
    }
    for c in &fresh {
        let result = run(client, c);
        if let Err(e) = &result {
            crate::log_info!("[server] command {} failed: {e}", c.kind);
        }
        report(client, &c.id, &result);
    }
    if let Some(u) = r.update {
        super::update::offer(client, u);
    }
    super::update::tick(state.in_call);
    wait
}

/// The heartbeat thread (engine). `state` reads the engine's switches and call.
pub fn spawn(state: Box<dyn Fn() -> EngineState + Send>) {
    let _ = std::thread::Builder::new().name("clearspeak-heartbeat".into()).spawn(move || {
        std::thread::sleep(Duration::from_secs(20));
        let mut frames_before: Option<u64> = None;
        loop {
            // Only for a server known to speak this API (agent.json, or a policy came from it).
            let client = if super::outbox::enabled() { super::client::Client::load() } else { None };
            let now = state();
            let wait = match client {
                Some(client) => beat(&client, &now, frames_before),
                None => {
                    super::conn::idle();
                    EVERY
                }
            };
            frames_before = Some(now.mic_frames);
            super::publish_link();
            std::thread::sleep(wait);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(id: &str) -> Command {
        Command { id: id.into(), kind: "message".into(), args: json!({"text": "hi"}) }
    }

    #[test]
    fn the_server_sets_the_heartbeat_pace_within_limits() {
        assert_eq!(next_wait(None), EVERY, "an older server: every 30 s as before");
        assert_eq!(next_wait(Some(10)), Duration::from_secs(10));
        assert_eq!(next_wait(Some(0)), Duration::from_secs(5));
        assert_eq!(next_wait(Some(100_000)), Duration::from_secs(300));
    }

    #[test]
    fn each_command_runs_once() {
        let (fresh, seen) = new_commands(&[cmd("a"), cmd("b"), cmd("a")], &["b".to_string()]);
        assert_eq!(fresh, vec![cmd("a")]);
        assert_eq!(seen, vec!["b".to_string(), "a".to_string()]);
        let (again, _) = new_commands(&[cmd("a")], &seen);
        assert!(again.is_empty());
        let many: Vec<String> = (0..300).map(|i| i.to_string()).collect();
        let (_, kept) = new_commands(&[cmd("new")], &many);
        assert_eq!(kept.len(), SEEN_KEEP);
        assert_eq!(kept.last().map(String::as_str), Some("new"));
    }

    #[test]
    fn the_state_word_puts_errors_first_then_attention() {
        let ok = EngineState { mic_on: true, mic_frames: 100, ..Default::default() };
        assert_eq!(state_word(&ok, false, false), "ok");
        let call = EngineState { in_call: true, ..ok.clone() };
        assert_eq!(state_word(&call, false, false), "in_call");
        assert_eq!(state_word(&call, false, true), "attention", "a required pre-shift check not done");
        assert_eq!(state_word(&EngineState { lowend_step: 2, ..call.clone() }, false, false), "attention");
        let broken = EngineState { problem: Some("no virtual microphone".into()), lowend_step: 2, ..call.clone() };
        assert_eq!(state_word(&broken, false, true), "error");
        assert_eq!(state_word(&call, true, false), "error", "a stopped microphone");
        assert_eq!(problem_text(&broken, false, true).as_deref(), broken.problem.as_deref());
        assert!(problem_text(&call, true, false).unwrap().contains("microphone"));
        assert_eq!(problem_text(&ok, false, false), None);
        assert!(problem_text(&call, false, true).unwrap().contains("pre-shift"), "attention says why");
        assert!(problem_text(&EngineState { lowend_step: 2, ..call.clone() }, false, false).unwrap().contains("saving CPU (step 2)"));
        assert!(mic_stalled(&ok, Some(100)));
        assert!(!mic_stalled(&ok, Some(90)));
        assert!(!mic_stalled(&ok, None), "nothing to compare with yet");
        assert!(!mic_stalled(&EngineState { mic_on: false, ..ok }, Some(100)), "a muted / switched-off mic is not broken");
    }

    #[test]
    fn heartbeat_body_and_reply() {
        let s = EngineState { in_call: true, call_app: "Teams".into(), nc: true, bvc: false, accent: true, accent_voice: "male 2".into(), ..Default::default() };
        let b = body(&s, state_word(&s, false, false), 17, 3, 1_796_000_000);
        assert_eq!(b["state"], "in_call");
        assert_eq!(b["features"], json!({"nc": true, "bvc": false, "accent": true}));
        assert_eq!(b["speaker"]["on"], json!(false), "the speaker side is always sent (all off by default)");
        assert_eq!(b["policy_ver"], 17);
        assert_eq!(b["outbox"], 3);
        let r: Reply = serde_json::from_str(
            r#"{"server_time":1,"policy_ver":18,"commands":[{"id":"c1","type":"listen.start","args":{"session":"s1"}}],"update":null}"#,
        )
        .unwrap();
        assert_eq!(r.policy_ver, 18);
        assert_eq!(r.commands[0].kind, "listen.start");
        assert!(r.update.is_none());
        let r: Reply = serde_json::from_str(r#"{"update":{"version":"1.5.0","sha256":"ab","size":5,"notes":"n"}}"#).unwrap();
        assert_eq!(r.update.unwrap().version, "1.5.0");
    }
}
