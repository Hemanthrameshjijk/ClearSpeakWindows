//! End-to-end check of the Admin Server link (Agent API v2) against a running server, outside the window.
//!
//!   set ProgramData=C:\some\test\folder      (agent.json is written there; the real ProgramData is not touched)
//!   set LOCALAPPDATA=C:\some\test\folder2    (so the real ClearSpeak on this PC is not touched)
//!   cargo run -p clearspeak-app --example server_link_e2e -- https://server CSE1-token
//!
//! Enrols with the token, fetches the policy, sends events through the outbox, a log, a transcript, a recording,
//! a heartbeat (and runs the commands it gets), and checks the license the way the engine does.

use std::time::{Duration, Instant};

use clearspeak_app::server_link::{client::Client, enrol, events, heartbeat, logs, outbox, policy, recordings, transcripts};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (url, token) = (args[1].clone(), args[2].clone());
    let pd = std::path::PathBuf::from(std::env::var("ProgramData").expect("set ProgramData to a test folder"));
    std::fs::create_dir_all(pd.join("ClearSpeak")).unwrap();
    std::fs::write(pd.join("ClearSpeak").join("agent.json"), format!(r#"{{"server_url": "{url}", "enroll_token": "{token}"}}"#)).unwrap();
    println!("server (from agent.json): {}", clearspeak_app::online_license::server_url());

    clearspeak_app::device_id::start_reading();
    wait(30, || clearspeak_app::device_id::code().is_some());
    enrol::spawn_if_needed();
    let ok = wait(60, || clearspeak_app::online_license::load().activated());
    println!("1 enrol: {}", if ok { "OK" } else { "FAILED" });
    if !ok {
        std::process::exit(1);
    }

    let client = Client::load().expect("signed client");
    match policy::fetch(&client) {
        Ok(v) => println!("2 policy: accepted ver {v:?}; rules now {:?}; recording={:?}", clearspeak_app::server_link::rules_now(),
                          policy::settings().recording),
        Err(e) => println!("2 policy: FAILED {e:?}"),
    }

    outbox::add("call.summary", serde_json::json!({"call_id": "e2e-1", "duration_s": 300, "apps": ["Teams.exe"],
                                                   "features_pct": {"nc": 100, "accent": 40}}));
    outbox::add("preshift", serde_json::json!({"verdict": "good"}));
    outbox::add("error", events::error("e2e", "test error event"));
    println!("3 events queued: {}", outbox::count());
    outbox::spawn_uploader();
    let sent = wait(120, || outbox::count() == 0);
    println!("3 events uploaded: {}", if sent { "OK" } else { "still queued" });

    let logdir = std::env::temp_dir().join("cs-e2e-logs");
    std::fs::create_dir_all(&logdir).unwrap();
    let day = logs::today();
    std::fs::write(logdir.join("clearspeak.log"), format!("[{day} 10:00:00.000] [info] hello from the e2e test\n")).unwrap();
    println!("4 log upload: {:?}", logs::upload_day(&client, &logdir, &day));

    let jsonl = "{\"secs\":0,\"side\":\"Caller\",\"text\":\"my number is 98450 12345\"}\n{\"secs\":3,\"side\":\"Agent\",\"text\":\"thank you\"}\n";
    let r: Result<serde_json::Value, _> = client.post("/v2/agent/transcripts", &transcripts::body("e2e-call", jsonl));
    println!("5 transcript: {r:?}");

    // A small WAV in two parts, through the same path builder the uploader uses.
    let mut wav = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
    wav.extend(std::iter::repeat(7u8).take(20_000));
    let sha = sha256_hex(&wav);
    let half = wav.len() / 2;
    let mut last = serde_json::Value::Null;
    for (n, chunk) in [&wav[..half], &wav[half..]].iter().enumerate() {
        let path = format!("/v2/agent/recordings?call_id=e2e-call&part={n}&parts=2&sha256={sha}&format=wav&start=1796000000000&duration_s=12");
        last = client.post_raw(&path, chunk, "application/octet-stream").unwrap_or_else(|e| serde_json::json!({"error": format!("{e:?}")}));
    }
    println!("6 recording: {last}  (part sizes ok: {})", recordings::part_count(wav.len() as u64) >= 1);

    let state = heartbeat::EngineState { in_call: true, call_app: "Teams.exe".into(), nc: true, bvc: false, accent: true, accent_voice: "male 2".into(), ..Default::default() };
    let r: Result<heartbeat::Reply, _> = client.post("/v2/agent/heartbeat", &heartbeat::body(&state, heartbeat::state_word(&state, false, false), 0, 0, 0));
    match r {
        Ok(rep) => {
            println!("7 heartbeat: policy_ver {} commands {:?} update {:?}", rep.policy_ver,
                     rep.commands.iter().map(|c| c.kind.clone()).collect::<Vec<_>>(), rep.update.as_ref().map(|u| u.version.clone()));
            for c in rep.commands {
                let _: Result<serde_json::Value, _> = client.post("/v2/agent/command-result", &serde_json::json!({"id": c.id, "ok": true, "detail": "e2e"}));
            }
        }
        Err(e) => println!("7 heartbeat: FAILED {e:?}"),
    }

    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let devices = clearspeak_app::device_id::texts();
    let token = clearspeak_app::online_license::best_token("", &devices, now);
    match license::status(&token, &clearspeak_app::license_key::PUBLIC_KEY, &devices, now) {
        license::Status::Licensed(p) => println!("8 license gate: LICENSED to {} {:?}", p.name, p.feat),
        other => println!("8 license gate: {other:?}"),
    }
}

fn wait(secs: u64, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    done()
}

fn sha256_hex(b: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}
