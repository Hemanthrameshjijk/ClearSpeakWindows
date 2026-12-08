//! Three phones on this PC calling each other over real SIP / RTP (127.0.0.1, no server): ringing, answer, audio,
//! hold, keypad tones, recording, do not disturb, conference, hang up.

use sip_phone::{Account, Command, Direction, LineState, Phone, RegState, Snapshot};
use std::time::{Duration, Instant};

fn wait(what: &str, secs: u64, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for: {what}");
}

fn phone(user: &str, port: u16, dir: &std::path::Path) -> Phone {
    let p = Phone::start(dir.to_path_buf()).expect("phone starts");
    p.send(Command::SignIn(Account {
        user: user.into(),
        local_ip: Some("127.0.0.1".parse().unwrap()),
        local_port: port,
        ..Default::default()
    }));
    wait(&format!("{user} ready"), 5, || p.snapshot().reg == RegState::On);
    p
}

fn tone(hz: f32) -> Vec<f32> {
    (0..8000).map(|i| 0.3 * (2.0 * std::f32::consts::PI * hz * i as f32 / 8000.0).sin()).collect()
}

fn heard(p: &Phone) -> f32 {
    let m = p.test_media();
    let m = m.lock().unwrap();
    let s = &m.last_speaker;
    if s.is_empty() {
        return 0.0;
    }
    (s.iter().map(|v| v * v).sum::<f32>() / s.len() as f32).sqrt()
}

fn line(p: &Phone, i: usize) -> sip_phone::LineSnap {
    p.snapshot().lines[i].clone()
}

fn last_call(s: &Snapshot) -> &sip_phone::CallRecord {
    s.history.first().expect("a call in the history")
}

#[test]
fn three_phones() {
    let dir = std::env::temp_dir().join(format!("sip-phone-test-{}", std::process::id()));
    let alice = phone("alice", 25180, &dir);
    let bob = phone("bob", 25181, &dir);
    let carol = phone("carol", 25182, &dir);
    alice.test_media().lock().unwrap().test_signal = Some(tone(1000.0));

    // --- Call, ring, answer, audio ---
    alice.send(Command::Dial { line: 0, target: "sip:bob@127.0.0.1:25181".into() });
    wait("bob rings", 5, || line(&bob, 0).state == LineState::Ringing);
    assert_eq!(line(&bob, 0).remote, "alice");
    assert_eq!(line(&alice, 0).state, LineState::Calling);
    wait("alice hears ringing", 3, || line(&alice, 0).ringing);
    bob.send(Command::Answer { line: 0 });
    wait("both connected", 5, || line(&alice, 0).state == LineState::Connected && line(&bob, 0).state == LineState::Connected);
    wait("bob hears alice's tone", 5, || heard(&bob) > 0.1);
    wait("packets counted", 3, || line(&bob, 0).rx_packets > 10 && line(&alice, 0).tx_packets > 10);

    // --- Hold and resume ---
    alice.send(Command::Hold { line: 0, on: true });
    wait("alice on hold", 3, || line(&alice, 0).state == LineState::Held);
    wait("bob sees the hold", 5, || line(&bob, 0).remote_hold);
    wait("bob hears nothing on hold", 3, || heard(&bob) < 0.01);
    alice.send(Command::Hold { line: 0, on: false });
    wait("bob sees the resume", 5, || !line(&bob, 0).remote_hold);
    wait("bob hears alice again", 5, || heard(&bob) > 0.1);

    // --- Keypad tones and recording ---
    let before = line(&bob, 0).rx_packets;
    alice.send(Command::Dtmf { line: 0, digit: '5' });
    alice.send(Command::Record { line: 0, on: true });
    wait("recording", 3, || line(&alice, 0).recording);
    std::thread::sleep(Duration::from_millis(600));
    alice.send(Command::Record { line: 0, on: false });
    wait("recording stopped", 3, || !line(&alice, 0).recording);
    wait("tone packets", 3, || line(&bob, 0).rx_packets > before);
    let wavs: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "wav")).collect();
    assert_eq!(wavs.len(), 1, "one recording");
    let r = hound::WavReader::open(wavs[0].path()).unwrap();
    assert_eq!(r.spec().channels, 2);
    assert!(r.duration() > 2000, "about half a second at 8 kHz: {}", r.duration());

    // --- Bob hangs up ---
    std::thread::sleep(Duration::from_millis(1100));
    bob.send(Command::Hangup { line: 0 });
    wait("alice idle", 5, || line(&alice, 0).state == LineState::Idle);
    let s = alice.snapshot();
    assert_eq!(last_call(&s).direction, Direction::Outgoing);
    assert!(last_call(&s).secs >= 1, "talk time counted");
    assert_eq!(last_call(&bob.snapshot()).direction, Direction::Incoming);

    // --- Do not disturb ---
    bob.send(Command::SetDnd(true));
    std::thread::sleep(Duration::from_millis(100));
    alice.send(Command::Dial { line: 0, target: "sip:bob@127.0.0.1:25181".into() });
    wait("alice told busy", 5, || line(&alice, 0).state == LineState::Idle && alice.snapshot().history.len() == 2);
    assert_eq!(last_call(&alice.snapshot()).note, "Busy");
    assert_eq!(last_call(&bob.snapshot()).direction, Direction::Missed);
    bob.send(Command::SetDnd(false));

    // --- Caller cancels before answer ---
    alice.send(Command::Dial { line: 0, target: "sip:bob@127.0.0.1:25181".into() });
    wait("bob rings again", 5, || line(&bob, 0).state == LineState::Ringing);
    alice.send(Command::Hangup { line: 0 });
    wait("bob stops ringing", 5, || line(&bob, 0).state == LineState::Idle);
    assert_eq!(last_call(&bob.snapshot()).direction, Direction::Missed);

    // --- Conference: alice calls bob and carol, joins them; carol hears bob through alice ---
    alice.test_media().lock().unwrap().test_signal = None;
    bob.test_media().lock().unwrap().test_signal = Some(tone(600.0));
    bob.send(Command::SetAutoAnswer(true));
    carol.send(Command::SetAutoAnswer(true));
    alice.send(Command::Dial { line: 0, target: "sip:bob@127.0.0.1:25181".into() });
    wait("bob auto-answers", 5, || line(&alice, 0).state == LineState::Connected);
    alice.send(Command::Dial { line: 1, target: "sip:carol@127.0.0.1:25182".into() });
    wait("carol auto-answers", 5, || line(&alice, 1).state == LineState::Connected);
    assert_eq!(line(&alice, 0).state, LineState::Held, "the first call went on hold");
    assert!(heard(&carol) < 0.01, "carol does not hear bob before the conference");
    alice.send(Command::Conference);
    wait("conference", 5, || line(&alice, 0).conf && line(&alice, 1).conf && line(&alice, 0).state == LineState::Connected);
    wait("carol hears bob through alice", 5, || heard(&carol) > 0.05);

    // --- Everyone hangs up ---
    alice.send(Command::Hangup { line: 0 });
    alice.send(Command::Hangup { line: 1 });
    wait("bob and carol idle", 5, || line(&bob, 0).state == LineState::Idle && line(&carol, 0).state == LineState::Idle);
    for p in [&alice, &bob, &carol] {
        p.send(Command::SignOut);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
