//! One block in the log per call: which app the call is in, which features were on and off when it started, every
//! switch changed during it, and at the end how long it was talked and how much of it each feature was on. The same
//! call goes to an Admin Server as `call.summary` (`server_link`): its `duration_s` is the call's talk time.
//!
//! **What a call is.** One customer call, from connected to hang-up, hold left out, found from the best signal
//! there is (the same order as automatic recording, `call_session`), whether or not recording is on:
//!
//! 1. **VICIdial** (the agent screen or the API is set up and answering): a call per customer the dialer puts
//!    through, from connected to hang-up; parked = on hold.
//! 2. **Voice**: the call app holds the microphone (the *line*) *and* someone speaks - the caller (when call audio
//!    reaches ClearSpeak) or the agent (the processed mic, `call_recorder::CallRecorder::take_voice`). It starts at
//!    the first voice and ends after [`CALLER_GONE_SECS`] with nobody speaking, or when the app lets go of the mic;
//!    the silence at the end is not counted. An open line with nobody talking is never a call, so a softphone that
//!    keeps its line to the dialer open all shift no longer makes one shift-long call. Once the caller's side is known
//!    to reach ClearSpeak (a caller was heard in the last [`CALLER_SIDE_PROVEN_SECS`]), the agent speaking alone (a
//!    chat between calls) only becomes a call when the caller is heard too.
//! 3. **Line only**: no voice can be measured at all (the mic path delivers nothing): the line itself, as before.
//!
//! With the "eyeBeam call" method (`call_session::METHOD_EYEBEAM`) the line is the softphone's own; the voice rule
//! applies inside it.
//!
//! The line is another app using a microphone (Teams, Zoom, a softphone, a browser call): Windows records that per
//! app under CapabilityAccessManager\ConsentStore\microphone, which works whatever device the app opened (our virtual
//! microphone included). ClearSpeak's own capture is left out.
//!
//! Runs once a second on the engine's tick thread. No call content, names or numbers are logged.

use crate::call_session::{CALLER_GONE_SECS, DIALER_LOST_SECS, VICIDIAL_RECENT_SECS};
use crate::vicidial::AgentState;

/// The app must hold the mic this long before the line counts as open (short tests and sound checks are not).
pub const START_AFTER_SECS: u32 = 3;
/// The mic must be free this long before the line counts as on hold (apps reopen the mic when switching devices).
pub const END_AFTER_SECS: u32 = 5;
/// A line whose app takes the mic again within this long after letting it go (a hold) is the same line; after that
/// it has closed.
pub const HOLD_GRACE_SECS: u32 = 120;
/// The caller's side counts as reaching ClearSpeak (so the agent speaking alone is not yet a call) only while a
/// caller was heard this recently: a cable that is set up but carries nothing must not hide every call.
pub const CALLER_SIDE_PROVEN_SECS: u32 = 3600;

/// What happened to the line or the call this second (lines: for automatic call recording, `call_session`).
#[derive(Clone, Debug, PartialEq)]
pub enum CallEvent {
    Started { apps: Vec<String> },
    /// The app let go of the mic (a line), or the call went on hold.
    Held,
    Resumed,
    /// `secs`: how long it lasted (a call: its talk time), up to the last second in use.
    Ended { secs: u32 },
}

/// One switch or setting as it is right now.
#[derive(Clone, Debug, PartialEq)]
pub struct Feature {
    pub name: String,
    /// What to print ("on", "off", "American male 2", "12").
    pub value: String,
    /// `Some` for on/off features: these get the "on for N% of the call" summary at the end.
    pub on: Option<bool>,
}

impl Feature {
    pub fn switch(name: &str, on: bool) -> Self {
        Self { name: name.into(), value: if on { "on" } else { "off" }.into(), on: Some(on) }
    }

    pub fn value(name: &str, value: impl Into<String>) -> Self {
        Self { name: name.into(), value: value.into(), on: None }
    }
}

/// Who spoke in the last second (`call_recorder::CallRecorder::take_voice`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Voice {
    /// The agent spoke (processed mic).
    pub agent: bool,
    /// The caller spoke, or hold music played (what the agent hears, when it goes through ClearSpeak).
    pub caller: bool,
    /// The mic path delivered audio (voice can be measured).
    pub agent_side: bool,
    /// Call audio reached ClearSpeak (routed through it, or captured from the call app).
    pub caller_side: bool,
}

/// What is known this second.
pub struct Signals<'a> {
    /// Programs other than ClearSpeak using a microphone now ([`mic_users`]).
    pub apps: &'a [String],
    /// "eyeBeam call" method: only the softphone's line counts.
    pub softphone_only: bool,
    /// VICIdial's fresh answer; `None` = not set up or not answering.
    pub vicidial: Option<&'a AgentState>,
    pub voice: Voice,
}

/// A line: an app holding a microphone (opened, on hold when it lets go, closed after [`HOLD_GRACE_SECS`]). Not a
/// call by itself.
#[derive(Default)]
pub struct Line {
    busy: u32,
    free: u32,
    open: Option<LineOpen>,
    events: Vec<CallEvent>,
}

struct LineOpen {
    apps: Vec<String>,
    secs: u32,
    used_secs: u32,
    held: bool,
}

impl Line {
    /// Open, or on hold and may come back.
    pub fn open(&self) -> bool {
        self.open.is_some()
    }

    pub fn held(&self) -> bool {
        self.open.as_ref().is_some_and(|o| o.held)
    }

    pub fn apps(&self) -> &[String] {
        self.open.as_ref().map_or(&[], |o| o.apps.as_slice())
    }

    /// The events since the last call (normally the one tick before).
    pub fn take_events(&mut self) -> Vec<CallEvent> {
        std::mem::take(&mut self.events)
    }

    /// Once a second with the programs using a microphone now. Returns this second's events (also kept for
    /// [`Self::take_events`]); log lines go to `log` when given.
    pub fn tick(&mut self, apps: &[String], log: Option<&mut Vec<String>>) -> Vec<CallEvent> {
        let mut out = Vec::new();
        let mut ev = Vec::new();
        let busy_now = !apps.is_empty();
        self.busy = if busy_now { self.busy + 1 } else { 0 };
        self.free = if busy_now { 0 } else { self.free + 1 };
        match &mut self.open {
            None => {
                if self.busy >= START_AFTER_SECS {
                    out.push(format!("[call] line open: {} has the microphone (a call once someone speaks)", apps.join(" + ")));
                    self.open = Some(LineOpen { apps: apps.to_vec(), secs: self.busy, used_secs: self.busy, held: false });
                    ev.push(CallEvent::Started { apps: apps.to_vec() });
                }
            }
            Some(o) if o.held && self.busy >= START_AFTER_SECS && !apps.iter().any(|a| o.apps.contains(a)) => {
                // Another app has held the mic long enough while this line was on hold: that is a new line, this one
                // is closed. (A moment's use, such as a sound check, is not.)
                self.close(&mut out, &mut ev);
            }
            Some(o) => {
                let own_app = apps.iter().any(|a| o.apps.contains(a));
                if o.held && busy_now && own_app {
                    o.held = false;
                    out.push(format!("[call] line: {} has the microphone again after {}", o.apps.join(" + "), duration(o.secs - o.used_secs)));
                    ev.push(CallEvent::Resumed);
                }
                // Only the line's own app keeps it going: another app using the mic during the hold does not.
                let busy_now = busy_now && !o.held;
                if busy_now && apps != o.apps.as_slice() {
                    out.push(format!("[call] apps using the mic now: {}", apps.join(" + ")));
                    o.apps = apps.to_vec();
                }
                o.secs += 1;
                if busy_now {
                    o.used_secs = o.secs;
                }
                if self.free >= END_AFTER_SECS && !o.held {
                    o.held = true;
                    out.push(format!("[call] line: microphone free (on hold, or closed if it stays free for {HOLD_GRACE_SECS} s)"));
                    ev.push(CallEvent::Held);
                }
                if self.free >= HOLD_GRACE_SECS {
                    self.close(&mut out, &mut ev);
                }
            }
        }
        if let Some(log) = log {
            log.extend(out);
        }
        self.events.extend(ev.iter().cloned());
        ev
    }

    fn close(&mut self, out: &mut Vec<String>, ev: &mut Vec<CallEvent>) {
        if let Some(o) = self.open.take() {
            let secs = o.used_secs.max(1);
            out.push(format!("[call] line closed: {} used the microphone for {}", o.apps.join(" + "), duration(secs)));
            ev.push(CallEvent::Ended { secs });
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Vicidial,
    Voice,
    Line,
}

fn source_name(s: Source) -> &'static str {
    match s {
        Source::Vicidial => "VICIdial: customer connected",
        Source::Voice => "someone speaking on the line",
        Source::Line => "the microphone; no voice can be measured",
    }
}

struct Call {
    source: Source,
    /// VICIdial's id for the customer (the dialer's call ID, or the agent screen's count).
    dialer_id: Option<String>,
    apps: Vec<String>,
    /// Seconds of the call so far, holds left out.
    secs: u32,
    last: Vec<Feature>,
    /// Seconds each on/off feature was on, in the order of `last`.
    on_secs: Vec<u32>,
    /// `secs` and `on_secs` at the last second talked: the call ends there, not when the wait for more ends.
    used_secs: u32,
    used_on: Vec<u32>,
    held: bool,
    held_for: u32,
    /// Seconds with nobody speaking (voice calls; reset by a hold).
    quiet: u32,
    /// The first second (unix ms) and the end of the last second talked.
    start_ms: u64,
    end_ms: u64,
    switches: Vec<Switch>,
    /// This call's id, made when it is confirmed as a call: the same id names its summary, recording and transcript
    /// for the Admin Server (`server_link`), so the server can join them. `None`: the agent speaking alone on a line
    /// whose caller side reaches ClearSpeak, not a call (yet).
    id: Option<String>,
}

/// One change of a switch or setting during a call.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Switch {
    pub name: String,
    pub from: String,
    pub to: String,
    /// Seconds into the call.
    pub at_s: u32,
}

/// A finished call, for the Admin Server's `call.summary` event (`server_link`). No names or numbers.
#[derive(Clone, Debug, PartialEq)]
pub struct CallSummary {
    /// The call's id (also used for its recording and transcript).
    pub call_id: String,
    /// The first second of the call and the end of the last second talked.
    pub start_ms: u64,
    pub end_ms: u64,
    /// Talk time: from the start to the last second talked, holds left out.
    pub duration_s: u32,
    pub apps: Vec<String>,
    /// Each on/off feature and the percent of the call it was on.
    pub features_pct: Vec<(String, u32)>,
    pub switches: Vec<Switch>,
    /// The last value of each other setting ("accent voice", "microphone", ...).
    pub values: Vec<(String, String)>,
}

/// Decides the calls, once a second ([`Self::tick`]).
#[derive(Default)]
pub struct CallTracker {
    /// Any app on a microphone, and the softphone alone ("eyeBeam call").
    line: Line,
    softphone: Line,
    softphone_only: bool,
    call: Option<Call>,
    events: Vec<CallEvent>,
    summaries: Vec<CallSummary>,
    /// Seconds since VICIdial last answered (`None` = not since start).
    vicidial_seen_ago: Option<u32>,
    /// Seconds VICIdial has not answered during a VICIdial call.
    dialer_lost: u32,
    /// Seconds since the caller was last heard (`None` = not since start).
    caller_heard_ago: Option<u32>,
    /// The id of a recording that started before the call was known: the next call to start takes it.
    offered_id: Option<String>,
    /// "Not a call" was logged; again only after the next real call.
    told_not_a_call: bool,
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// "on: a, b | off: c | accent: American male 2, mic boost dB: 12".
pub fn summary(features: &[Feature]) -> String {
    let pick = |want: Option<bool>| features.iter().filter(|f| f.on == want).map(|f| f.name.as_str()).collect::<Vec<_>>();
    let values: Vec<String> = features.iter().filter(|f| f.on.is_none()).map(|f| format!("{}: {}", f.name, f.value)).collect();
    let list = |v: Vec<&str>| if v.is_empty() { "none".to_string() } else { v.join(", ") };
    format!("on: {} | off: {} | {}", list(pick(Some(true))), list(pick(Some(false))), values.join(", "))
}

fn duration(secs: u32) -> String {
    match secs {
        s if s < 60 => format!("{s} s"),
        s if s < 3600 => format!("{} min {} s", s / 60, s % 60),
        s => format!("{} h {} min", s / 3600, (s % 3600) / 60),
    }
}

impl CallTracker {
    /// A customer call is going on now (not just an open line).
    pub fn in_call(&self) -> bool {
        self.call.as_ref().is_some_and(|c| c.id.is_some())
    }

    /// The id of the call going on now.
    pub fn call_id(&self) -> Option<&str> {
        self.call.as_ref().and_then(|c| c.id.as_deref())
    }

    /// The app the call going on now is in.
    pub fn call_app(&self) -> Option<&str> {
        self.call.as_ref().filter(|c| c.id.is_some()).and_then(|c| c.apps.first()).map(String::as_str)
    }

    /// The line: any app on a microphone, or (`softphone`) the softphone alone.
    pub fn line(&self, softphone: bool) -> &Line {
        if softphone {
            &self.softphone
        } else {
            &self.line
        }
    }

    pub fn line_mut(&mut self, softphone: bool) -> &mut Line {
        if softphone {
            &mut self.softphone
        } else {
            &mut self.line
        }
    }

    /// The calls' events since the last call (normally the one tick before).
    pub fn take_events(&mut self) -> Vec<CallEvent> {
        std::mem::take(&mut self.events)
    }

    /// The calls that ended since the last call.
    pub fn take_summaries(&mut self) -> Vec<CallSummary> {
        std::mem::take(&mut self.summaries)
    }

    /// Before [`Self::tick`]: the id of a recording that started before any call was known (and no call has taken
    /// yet). A call that starts this second takes it, so its summary, recording and transcript share one id.
    pub fn offer_id(&mut self, id: Option<String>) {
        self.offered_id = id;
    }

    /// Call once a second with what is known now, the features as they are now and a few figures that are only
    /// printed at the start and the end (exposure, loud sounds blocked). Returns the lines to log.
    pub fn tick(&mut self, s: &Signals, features: Vec<Feature>, stats: &str) -> Vec<String> {
        let mut out = Vec::new();
        let line_events = self.line.tick(s.apps, Some(&mut out));
        let soft_apps: Vec<String> = s.apps.iter().filter(|a| crate::call_session::is_softphone(a)).cloned().collect();
        let soft_events = self.softphone.tick(&soft_apps, None);
        if s.softphone_only != self.softphone_only {
            // The way calls are found changed: its signals cannot end a call the old way started.
            self.softphone_only = s.softphone_only;
            out.extend(self.end(stats));
        }
        let (line, events) = if s.softphone_only { (&self.softphone, &soft_events) } else { (&self.line, &line_events) };
        let line_ended = events.iter().any(|e| matches!(e, CallEvent::Ended { .. }));
        let (line_open, line_held) = (line.open(), line.held());
        let line_apps = line.apps().to_vec();

        let v = s.voice;
        if v.caller {
            self.caller_heard_ago = Some(0);
        } else if let Some(a) = self.caller_heard_ago.as_mut() {
            *a += 1;
        }
        let caller_side = v.caller_side && self.caller_heard_ago.is_some_and(|a| a < CALLER_SIDE_PROVEN_SECS);
        let voiced = v.agent || v.caller;
        let voice_known = v.agent_side || v.caller_side;
        // The agent's voice alone makes it a call only while the caller's side cannot be heard.
        let confirms = v.caller || !caller_side;

        if let Some(state) = s.vicidial {
            self.vicidial_seen_ago = Some(0);
            self.dialer_lost = 0;
            match state {
                AgentState::InCall { call_id, parked, .. } => {
                    // The same customer: the call going on (also one found by voice before the dialer answered).
                    let same = self
                        .call
                        .as_ref()
                        .is_some_and(|c| c.dialer_id.as_ref() == Some(call_id) || (c.source != Source::Vicidial && c.dialer_id.is_none()));
                    if !same {
                        out.extend(self.end(stats));
                        let apps = if line_apps.is_empty() { vec!["VICIdial".to_string()] } else { line_apps.clone() };
                        self.start(Source::Vicidial, apps, &features);
                    }
                    if let Some(c) = self.call.as_mut() {
                        c.source = Source::Vicidial;
                        c.dialer_id = Some(call_id.clone());
                    }
                    self.confirm(stats, &mut out);
                    self.second(&features, &line_apps, *parked, true, &mut out);
                }
                AgentState::NoCustomer(_) => out.extend(self.end(stats)),
            }
        } else {
            if let Some(a) = self.vicidial_seen_ago.as_mut() {
                *a += 1;
            }
            let vicidial_recent = self.vicidial_seen_ago.is_some_and(|a| a < VICIDIAL_RECENT_SECS);
            match self.call.as_ref().map(|c| c.source) {
                // The dialer stopped answering (or its page is hidden) during a customer's call: the call goes on
                // while the line does; after a while without an answer the voice rule takes over.
                Some(Source::Vicidial) => {
                    self.dialer_lost += 1;
                    if line_ended {
                        out.extend(self.end(stats));
                    } else {
                        if self.dialer_lost >= DIALER_LOST_SECS {
                            if let Some(c) = self.call.as_mut() {
                                c.source = Source::Voice; // keeps the dialer's id: if it answers again, the same call
                                c.quiet = 0;
                            }
                        }
                        // Talked while someone speaks (or always, when voice cannot be measured): the silence
                        // after a hang-up the dialer could not report is not counted.
                        self.second(&features, &line_apps, line_held, voiced || !voice_known, &mut out);
                    }
                }
                Some(Source::Voice) => {
                    if line_ended || !line_open {
                        out.extend(self.end(stats));
                    } else if line_held {
                        self.second(&features, &line_apps, true, false, &mut out);
                    } else {
                        let (quiet, tentative_secs) = match self.call.as_mut() {
                            Some(c) => {
                                c.quiet = if voiced { 0 } else { c.quiet + 1 };
                                (c.quiet, c.id.is_none().then_some(c.secs))
                            }
                            None => (0, None),
                        };
                        if quiet >= CALLER_GONE_SECS {
                            out.extend(self.end(stats));
                        } else if confirms {
                            self.confirm(stats, &mut out);
                            self.second(&features, &line_apps, false, voiced, &mut out);
                        } else if tentative_secs.is_some_and(|t| t >= CALLER_GONE_SECS) {
                            // The agent has spoken alone for a minute: not a customer call. Look again from now.
                            out.extend(self.end(stats));
                            if voiced {
                                self.start(Source::Voice, line_apps.clone(), &features);
                                self.second(&features, &line_apps, false, true, &mut out);
                            }
                        } else {
                            self.second(&features, &line_apps, false, voiced, &mut out);
                        }
                    }
                }
                Some(Source::Line) => {
                    if line_ended || !line_open {
                        out.extend(self.end(stats));
                    } else if voice_known {
                        // Voice can be measured again: the voice rule from here on.
                        if let Some(c) = self.call.as_mut() {
                            c.source = Source::Voice;
                            c.quiet = 0;
                        }
                        self.second(&features, &line_apps, line_held, voiced && !line_held, &mut out);
                    } else {
                        self.second(&features, &line_apps, line_held, !line_held, &mut out);
                    }
                }
                None => {
                    // A customer call is found by VICIdial while it answers (or answered moments ago).
                    if line_open && !line_held && !vicidial_recent {
                        if !voice_known {
                            self.start(Source::Line, line_apps.clone(), &features);
                            self.confirm(stats, &mut out);
                            self.second(&features, &line_apps, false, true, &mut out);
                        } else if voiced {
                            self.start(Source::Voice, line_apps.clone(), &features);
                            if confirms {
                                self.confirm(stats, &mut out);
                            }
                            self.second(&features, &line_apps, false, true, &mut out);
                        }
                    }
                }
            }
        }
        self.offered_id = None;
        out
    }

    fn start(&mut self, source: Source, apps: Vec<String>, features: &[Feature]) {
        let zeros = vec![0; features.len()];
        self.call = Some(Call {
            source,
            dialer_id: None,
            apps,
            secs: 0,
            last: features.to_vec(),
            on_secs: zeros.clone(),
            used_secs: 0,
            used_on: zeros,
            held: false,
            held_for: 0,
            quiet: 0,
            // The second that started it is part of it.
            start_ms: unix_ms().saturating_sub(1000),
            end_ms: 0,
            switches: Vec::new(),
            id: None,
        });
    }

    /// It is a customer call: give it its id and log its start.
    fn confirm(&mut self, stats: &str, out: &mut Vec<String>) {
        let Some(c) = self.call.as_mut() else { return };
        if c.id.is_some() {
            return;
        }
        c.id = Some(self.offered_id.take().unwrap_or_else(crate::server_link::outbox::uuid));
        let earlier = if c.secs > 0 { format!(", first voice {} ago", duration(c.secs)) } else { String::new() };
        out.push(format!("[call] started in {} (found by {}{earlier}) | {}", c.apps.join(" + "), source_name(c.source), summary(&c.last)));
        if !stats.is_empty() {
            out.push(format!("[call] at start: {stats}"));
        }
        self.events.push(CallEvent::Started { apps: c.apps.clone() });
        self.told_not_a_call = false;
    }

    /// One second of the call: switches changed, on hold or not, and (`talk`) whether it was talked.
    fn second(&mut self, features: &[Feature], line_apps: &[String], held: bool, talk: bool, out: &mut Vec<String>) {
        let Some(call) = self.call.as_mut() else { return };
        let confirmed = call.id.is_some();
        if !line_apps.is_empty() && line_apps != call.apps.as_slice() && !held {
            call.apps = line_apps.to_vec();
        }
        for f in features {
            match call.last.iter().position(|l| l.name == f.name) {
                Some(i) if call.last[i].value != f.value => {
                    if confirmed {
                        out.push(format!(
                            "[call] {} changed: {} -> {} ({} into the call)",
                            f.name,
                            call.last[i].value,
                            f.value,
                            duration(call.secs)
                        ));
                    }
                    call.switches.push(Switch { name: f.name.clone(), from: call.last[i].value.clone(), to: f.value.clone(), at_s: call.secs });
                    call.last[i] = f.clone();
                }
                Some(_) => {}
                None => {
                    call.last.push(f.clone());
                    call.on_secs.push(0);
                    call.used_on.push(0);
                }
            }
        }
        if held != call.held {
            call.held = held;
            if held {
                call.held_for = 0;
                call.quiet = 0;
                if confirmed {
                    out.push("[call] on hold (not counted as talk time)".into());
                    self.events.push(CallEvent::Held);
                }
            } else if confirmed {
                out.push(format!("[call] resumed after {} on hold", duration(call.held_for)));
                self.events.push(CallEvent::Resumed);
            }
        }
        if held {
            call.held_for += 1;
            return;
        }
        call.secs += 1;
        for (i, l) in call.last.iter().enumerate() {
            if l.on == Some(true) {
                call.on_secs[i] += 1;
            }
        }
        if talk {
            call.used_secs = call.secs;
            call.used_on.clone_from(&call.on_secs);
            call.end_ms = unix_ms();
        }
    }

    /// Ends the call now (also when the engine quits) and returns its summary lines; nothing when no call is going
    /// on.
    pub fn end(&mut self, stats: &str) -> Vec<String> {
        let Some(call) = self.call.take() else { return Vec::new() };
        let Some(id) = call.id.clone() else {
            if std::mem::replace(&mut self.told_not_a_call, true) {
                return Vec::new();
            }
            return vec!["[call] only the agent spoke on the open line (the caller was not heard): not a call".into()];
        };
        let secs = call.used_secs.max(1);
        self.events.push(CallEvent::Ended { secs });
        let (mut whole, mut part, mut never) = (Vec::new(), Vec::new(), Vec::new());
        let mut features_pct = Vec::new();
        for (i, l) in call.last.iter().enumerate() {
            if l.on.is_none() {
                continue;
            }
            let on = call.used_on.get(i).copied().unwrap_or(0);
            let pct = (on.min(secs) as f64 * 100.0 / secs as f64).round() as u32;
            features_pct.push((l.name.clone(), pct));
            match pct {
                100.. => whole.push(l.name.clone()),
                0 => never.push(l.name.clone()),
                p => part.push(format!("{} {p}%", l.name)),
            }
        }
        let end_ms = if call.end_ms > call.start_ms { call.end_ms } else { call.start_ms + secs as u64 * 1000 };
        self.summaries.push(CallSummary {
            call_id: id,
            start_ms: call.start_ms,
            end_ms,
            duration_s: secs,
            apps: call.apps.clone(),
            features_pct,
            switches: call.switches.clone(),
            values: call.last.iter().filter(|l| l.on.is_none()).map(|l| (l.name.clone(), l.value.clone())).collect(),
        });
        let list = |v: Vec<String>| if v.is_empty() { "none".to_string() } else { v.join(", ") };
        let mut out = vec![
            format!("[call] ended in {} after {} of talk time", call.apps.join(" + "), duration(secs)),
            format!(
                "[call] on the whole call: {} | on part of it: {} | off the whole call: {}",
                list(whole),
                list(part),
                list(never)
            ),
        ];
        if !stats.is_empty() {
            out.push(format!("[call] at end: {stats}"));
        }
        out
    }
}

/// "C:#Program Files#...#ms-teams.exe" -> "ms-teams.exe"; "MSTeams_8wekyb3d8bbwe" -> "MSTeams".
pub fn app_name(key: &str, packaged: bool) -> String {
    if packaged {
        key.split('_').next().unwrap_or(key).to_string()
    } else {
        key.rsplit('#').next().unwrap_or(key).to_string()
    }
}

fn is_ours(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    l.contains("clearspeak") || l.contains("clearnai")
}

/// Apps other than ClearSpeak that have a microphone open right now, sorted. Empty when it cannot be read.
///
/// Two sources: Windows' privacy record (the registry, below) and the audio sessions capturing from each microphone
/// right now (`sessions`). The record alone is not enough: on some Windows builds it stops being updated.
#[cfg(windows)]
pub fn mic_users() -> Vec<String> {
    let mut out = registry_mic_users();
    out.extend(sessions::capturing_apps());
    out.retain(|n| !is_ours(n));
    out.sort();
    out.dedup();
    out
}

#[cfg(windows)]
fn registry_mic_users() -> Vec<String> {
    use reg::*;
    let mut out = Vec::new();
    let Some(root) = Key::open(None, r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone") else {
        return out;
    };
    for sub in root.subkeys() {
        if sub == "NonPackaged" {
            if let Some(np) = Key::open(Some(&root), &sub) {
                for exe in np.subkeys() {
                    if Key::open(Some(&np), &exe).is_some_and(|k| k.in_use()) {
                        out.push(app_name(&exe, false));
                    }
                }
            }
        } else if Key::open(Some(&root), &sub).is_some_and(|k| k.in_use()) {
            out.push(app_name(&sub, true));
        }
    }
    out.retain(|n| !is_ours(n));
    out.sort();
    out.dedup();
    out
}

#[cfg(not(windows))]
pub fn mic_users() -> Vec<String> {
    Vec::new()
}

/// Programs (other than ClearSpeak) streaming from a microphone right now, with their process ids.
#[cfg(windows)]
pub fn mic_user_pids() -> Vec<(u32, String)> {
    let mut out = sessions::capturing_pids();
    out.retain(|(_, n)| !is_ours(n));
    out
}

#[cfg(not(windows))]
pub fn mic_user_pids() -> Vec<(u32, String)> {
    Vec::new()
}

/// Which of the programs on a microphone is the call app whose sound should be captured as the caller: a softphone
/// (eyeBeam, X-Lite, Bria) first, otherwise the first other program. Never ClearSpeak itself.
pub fn pick_call_app(using_mic: &[(u32, String)]) -> Option<(u32, String)> {
    let others = || using_mic.iter().filter(|(_, n)| !is_ours(n));
    others().find(|(_, n)| crate::call_session::is_softphone(n)).or_else(|| others().next()).cloned()
}

/// Which programs are capturing from a microphone right now: every active capture device's audio sessions in the
/// "active" state (streaming), by the program's file name.
#[cfg(windows)]
mod sessions {
    use windows::core::Interface;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Media::Audio::{
        eCapture, AudioSessionStateActive, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator, MMDeviceEnumerator,
        DEVICE_STATE_ACTIVE,
    };
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED};
    use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};

    fn exe_name(pid: u32) -> Option<String> {
        // SAFETY: the handle is closed below; the buffer length is passed in and updated.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
            let _ = CloseHandle(h);
            ok.then(|| String::from_utf16_lossy(&buf[..len as usize]).rsplit('\\').next().unwrap_or_default().to_string())
        }
    }

    pub fn capturing_apps() -> Vec<String> {
        capturing_pids().into_iter().map(|(_, name)| name).collect()
    }

    /// Like `capturing_apps`, with each program's process id.
    pub fn capturing_pids() -> Vec<(u32, String)> {
        let mut out = Vec::new();
        // SAFETY: COM calls on interfaces that stay alive for the call; errors end the scan of that device.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { return out };
            let Ok(devices) = en.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) else { return out };
            for i in 0..devices.GetCount().unwrap_or(0) {
                let Ok(dev) = devices.Item(i) else { continue };
                let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
                let Ok(list) = mgr.GetSessionEnumerator() else { continue };
                for j in 0..list.GetCount().unwrap_or(0) {
                    let Ok(s) = list.GetSession(j) else { continue };
                    if s.GetState().ok() != Some(AudioSessionStateActive) {
                        continue;
                    }
                    let Ok(s2) = s.cast::<IAudioSessionControl2>() else { continue };
                    if let Some(pid) = s2.GetProcessId().ok().filter(|&p| p != 0) {
                        if let Some(name) = exe_name(pid) {
                            out.push((pid, name));
                        }
                    }
                }
            }
        }
        out
    }
}

#[cfg(windows)]
mod reg {
    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
    const KEY_READ: u32 = 0x20019;
    const ERROR_SUCCESS: i32 = 0;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(hkey: isize, sub_key: *const u16, options: u32, sam: u32, out: *mut isize) -> i32;
        fn RegEnumKeyExW(
            hkey: isize,
            index: u32,
            name: *mut u16,
            name_len: *mut u32,
            reserved: *mut u32,
            class: *mut u16,
            class_len: *mut u32,
            last_write: *mut u64,
        ) -> i32;
        fn RegQueryValueExW(hkey: isize, name: *const u16, reserved: *mut u32, ty: *mut u32, data: *mut u8, len: *mut u32) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub struct Key(isize);

    impl Key {
        pub fn open(parent: Option<&Key>, path: &str) -> Option<Key> {
            let mut h = 0isize;
            let p = wide(path);
            // SAFETY: `p` is NUL-terminated and `h` receives the handle, closed in `Drop`.
            let rc = unsafe { RegOpenKeyExW(parent.map_or(HKEY_CURRENT_USER, |k| k.0), p.as_ptr(), 0, KEY_READ, &mut h) };
            (rc == ERROR_SUCCESS).then_some(Key(h))
        }

        pub fn subkeys(&self) -> Vec<String> {
            let mut out = Vec::new();
            let mut buf = vec![0u16; 1024];
            for i in 0.. {
                let mut len = buf.len() as u32;
                // SAFETY: `buf` holds `len` u16s; the optional out-parameters are null.
                let rc = unsafe {
                    RegEnumKeyExW(
                        self.0,
                        i,
                        buf.as_mut_ptr(),
                        &mut len,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                };
                if rc != ERROR_SUCCESS {
                    break; // ERROR_NO_MORE_ITEMS, or a name too long to be an app
                }
                out.push(String::from_utf16_lossy(&buf[..len as usize]));
            }
            out
        }

        fn qword(&self, name: &str) -> Option<u64> {
            let n = wide(name);
            let mut v = 0u64;
            let mut len = 8u32;
            // SAFETY: `v` is 8 bytes and `len` says so.
            let rc = unsafe {
                RegQueryValueExW(self.0, n.as_ptr(), std::ptr::null_mut(), std::ptr::null_mut(), &mut v as *mut u64 as *mut u8, &mut len)
            };
            (rc == ERROR_SUCCESS && len == 8).then_some(v)
        }

        /// Windows sets LastUsedTimeStart when the app opens the mic and LastUsedTimeStop (0 while open) when it closes it.
        pub fn in_use(&self) -> bool {
            self.qword("LastUsedTimeStart").unwrap_or(0) > 0 && self.qword("LastUsedTimeStop") == Some(0)
        }
    }

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: the handle came from RegOpenKeyExW and is closed once.
            unsafe { RegCloseKey(self.0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feats(bvc: bool, accent: &str) -> Vec<Feature> {
        vec![
            Feature::switch("mic voices", bvc),
            Feature::switch("caller noise", false),
            Feature::switch("accent", accent != "off"),
            Feature::value("accent voice", accent),
        ]
    }

    /// One agent PC, second by second.
    struct H {
        t: CallTracker,
        apps: Vec<String>,
        soft: bool,
        vici: Option<AgentState>,
        voice: Voice,
        f: Vec<Feature>,
        lines: Vec<String>,
    }

    impl H {
        /// The mic path runs (voice can be measured); no call audio reaches ClearSpeak.
        fn new() -> Self {
            Self {
                t: CallTracker::default(),
                apps: vec![],
                soft: false,
                vici: None,
                voice: Voice { agent_side: true, ..Voice::default() },
                f: feats(true, "off"),
                lines: vec![],
            }
        }
        /// `app` takes the mic and has held it long enough to count as an open line (nobody speaking yet).
        fn line(mut self, app: &str) -> Self {
            self.apps = vec![app.to_string()];
            self.run(START_AFTER_SECS);
            self
        }
        fn run(&mut self, secs: u32) -> &mut Self {
            for _ in 0..secs {
                let s = Signals { apps: &self.apps, softphone_only: self.soft, vicidial: self.vici.as_ref(), voice: self.voice };
                let l = self.t.tick(&s, self.f.clone(), "");
                self.lines.extend(l);
            }
            self
        }
        /// `secs` seconds with the agent / the caller speaking (or nobody).
        fn talk(&mut self, agent: bool, caller: bool, secs: u32) -> &mut Self {
            self.voice.agent = agent;
            self.voice.caller = caller;
            self.run(secs)
        }
        fn quiet(&mut self, secs: u32) -> &mut Self {
            self.talk(false, false, secs)
        }
        fn durations(&mut self) -> Vec<u32> {
            self.t.take_summaries().iter().map(|s| s.duration_s).collect()
        }
    }

    fn in_call(id: &str, parked: bool) -> AgentState {
        AgentState::InCall { call_id: id.into(), phone: "5551234".into(), parked }
    }

    #[test]
    fn an_always_open_line_gives_one_summary_per_customer_with_its_talk_time() {
        let mut h = H::new().line("eyeBeam.exe");
        h.quiet(600);
        assert!(!h.t.in_call(), "10 minutes of an open line with nobody talking is not a call");
        // Customer 1: 90 s of conversation, then minutes of silence on the open line.
        h.talk(true, false, 90).quiet(300);
        // Customer 2: a 20 s pause inside the call is part of it.
        h.talk(true, false, 50).quiet(20).talk(true, false, 50).quiet(400);
        // Customer 3.
        h.talk(true, false, 45);
        assert!(h.t.in_call());
        h.quiet(CALLER_GONE_SECS);
        assert!(!h.t.in_call());
        let s = h.t.take_summaries();
        assert_eq!(s.iter().map(|s| s.duration_s).collect::<Vec<_>>(), [90, 120, 45], "the silence after each call is not talk time");
        assert!(s[0].call_id != s[1].call_id && s[1].call_id != s[2].call_id, "each call its own id");
        assert!(s.iter().all(|s| s.apps == ["eyeBeam.exe"]));
        assert!(s.iter().all(|s| s.end_ms > s.start_ms));
    }

    #[test]
    fn an_idle_line_open_all_shift_is_never_a_call() {
        let mut h = H::new().line("eyeBeam.exe");
        h.voice.caller_side = true; // call audio flows, but it is silent
        h.quiet(8 * 3600);
        assert!(!h.t.in_call());
        assert!(h.durations().is_empty());
    }

    #[test]
    fn the_caller_alone_also_makes_a_call() {
        let mut h = H::new().line("ms-teams.exe");
        h.voice.caller_side = true;
        h.talk(false, true, 30).talk(true, false, 30).quiet(CALLER_GONE_SECS);
        assert_eq!(h.durations(), [60]);
    }

    #[test]
    fn with_the_caller_heard_on_this_pc_the_agent_alone_is_not_a_call() {
        let mut h = H::new().line("eyeBeam.exe");
        h.voice.caller_side = true;
        h.talk(true, true, 20).quiet(CALLER_GONE_SECS);
        assert_eq!(h.durations(), [20], "a real call: the caller's side is known to reach ClearSpeak");
        // A chat with a colleague between calls: only the agent speaks.
        h.talk(true, false, 30).quiet(CALLER_GONE_SECS);
        assert!(h.durations().is_empty(), "not a call");
        assert!(h.lines.iter().any(|l| l.contains("not a call")), "{:?}", h.lines);
        // A long chat restarts the look-out every minute, so a call after it is not dated back to its start.
        h.talk(true, false, 300);
        assert!(!h.t.in_call());
        // Outbound: the agent says hello, then the customer answers. The call starts at the hello.
        h.quiet(CALLER_GONE_SECS).talk(true, false, 5).talk(true, true, 25);
        assert!(h.t.in_call());
        h.quiet(CALLER_GONE_SECS);
        assert_eq!(h.durations(), [30]);
    }

    #[test]
    fn vicidial_one_call_per_customer_with_park_left_out() {
        let mut h = H::new().line("eyeBeam.exe");
        h.vici = Some(AgentState::NoCustomer("READY".into()));
        h.talk(true, false, 120);
        assert!(!h.t.in_call(), "talking while the dialer says no customer is not a call");
        h.vici = Some(in_call("M1", false));
        h.quiet(1);
        assert!(h.t.in_call(), "the dialer knows: connected is a call even before anyone speaks");
        assert_eq!(h.t.call_app(), Some("eyeBeam.exe"));
        h.talk(true, true, 39);
        h.vici = Some(in_call("M1", true));
        h.quiet(30);
        h.vici = Some(in_call("M1", false));
        h.talk(true, true, 30);
        // The next customer put straight through.
        h.vici = Some(in_call("M2", false));
        h.talk(true, true, 25);
        h.vici = Some(AgentState::NoCustomer("INCALL DISPO".into()));
        h.talk(true, false, 10);
        let s = h.t.take_summaries();
        assert_eq!(s.iter().map(|s| s.duration_s).collect::<Vec<_>>(), [70, 25], "40 + 30 talked, the 30 s parked left out");
        assert_ne!(s[0].call_id, s[1].call_id);
        assert!(!h.t.in_call());
    }

    #[test]
    fn vicidial_without_a_softphone_line_still_counts_the_customer() {
        let mut h = H::new();
        h.vici = Some(in_call("M1", false));
        h.run(45);
        h.vici = Some(AgentState::NoCustomer("PAUSED".into()));
        h.run(1);
        let s = h.t.take_summaries();
        assert_eq!(s[0].duration_s, 45);
        assert_eq!(s[0].apps, ["VICIdial"]);
    }

    #[test]
    fn a_call_found_by_voice_becomes_the_dialers_call_when_it_answers() {
        let mut h = H::new().line("eyeBeam.exe");
        h.talk(true, false, 10);
        let id = h.t.call_id().unwrap().to_string();
        h.vici = Some(in_call("M1", false));
        h.talk(true, false, 10);
        assert_eq!(h.t.call_id(), Some(id.as_str()), "the same call");
        h.vici = Some(AgentState::NoCustomer("DISPO".into()));
        h.run(1);
        assert_eq!(h.durations(), [20]);
    }

    #[test]
    fn a_hidden_vicidial_page_keeps_the_call_and_drops_the_silence_after_it() {
        let mut h = H::new().line("eyeBeam.exe");
        h.vici = Some(in_call("M1", false));
        h.talk(true, true, 50);
        h.vici = None; // the agent switched browser tab; the customer hung up meanwhile
        h.quiet(DIALER_LOST_SECS - 1);
        assert!(h.t.in_call(), "kept while the dialer is not answering");
        h.quiet(CALLER_GONE_SECS + 1);
        assert!(!h.t.in_call());
        assert_eq!(h.durations(), [50]);
        // While VICIdial answered recently, the open line's voice does not start calls of its own.
        h.talk(true, false, 30);
        assert!(!h.t.in_call());
    }

    #[test]
    fn a_hold_inside_a_call_is_not_talk_time() {
        let mut h = H::new().line("eyeBeam.exe");
        h.talk(true, false, 40);
        let id = h.t.call_id().unwrap().to_string();
        let apps = std::mem::take(&mut h.apps);
        h.talk(true, false, 60); // the app let go of the mic (hold): whatever is said meanwhile is not the call
        h.apps = apps;
        h.talk(true, false, 20);
        assert_eq!(h.t.call_id(), Some(id.as_str()), "a hold keeps the call and its id");
        h.quiet(CALLER_GONE_SECS);
        // 40 talked + the seconds until the free mic counted as a hold + 20 after it.
        assert_eq!(h.durations(), [40 + END_AFTER_SECS - 1 + 20]);
        let ev = h.t.take_events();
        assert!(ev.contains(&CallEvent::Held) && ev.contains(&CallEvent::Resumed), "{ev:?}");
    }

    #[test]
    fn the_app_letting_go_of_the_mic_ends_the_call() {
        let mut h = H::new().line("Zoom.exe");
        h.talk(true, false, 30);
        h.apps.clear();
        h.quiet(HOLD_GRACE_SECS);
        assert!(!h.t.in_call());
        assert_eq!(h.durations(), [30]);
        assert!(matches!(h.t.take_events().last(), Some(CallEvent::Ended { secs: 30 })));
    }

    #[test]
    fn eyebeam_method_only_the_softphone_and_only_while_someone_speaks() {
        if std::env::var("CLEARSPEAK_CALL_APPS").is_ok() {
            return; // overridden on this machine
        }
        let mut h = H::new().line("chrome.exe");
        h.soft = true;
        h.talk(true, false, 60);
        assert!(!h.t.in_call(), "another app on the mic is not an eyeBeam call");
        h.apps = vec!["eyeBeam.exe".into()];
        h.quiet(600);
        assert!(!h.t.in_call(), "eyeBeam's line open with nobody on it");
        h.talk(true, false, 70).quiet(200).talk(true, false, 35).quiet(CALLER_GONE_SECS);
        assert_eq!(h.durations(), [70, 35]);
    }

    #[test]
    fn with_no_voice_measured_the_line_is_the_call() {
        let mut h = H::new().line("ms-teams.exe");
        h.voice = Voice::default(); // the mic path delivers nothing
        h.run(100);
        assert!(h.t.in_call());
        h.apps.clear();
        h.run(HOLD_GRACE_SECS);
        // From the second the line opened, to the last second the app held the mic.
        assert_eq!(h.durations(), [100 + END_AFTER_SECS - 1]);
    }

    #[test]
    fn a_recording_started_before_the_call_gives_it_its_id() {
        let mut h = H::new().line("eyeBeam.exe");
        h.quiet(10);
        h.t.offer_id(Some("rec-1".into()));
        h.quiet(1);
        assert!(h.t.call_id().is_none(), "no call yet: the offer lapses");
        h.t.offer_id(Some("rec-1".into()));
        h.talk(true, false, 1);
        assert_eq!(h.t.call_id(), Some("rec-1"), "the call takes the recording's id");
        h.talk(true, false, 9).quiet(CALLER_GONE_SECS);
        assert_eq!(h.t.take_summaries()[0].call_id, "rec-1");
        h.t.offer_id(None);
        h.talk(true, false, 5);
        let id = h.t.call_id().expect("in a call").to_string();
        assert_eq!(id.len(), 36, "otherwise a new id, known from the call's first second (a recording starting now takes it)");
    }

    #[test]
    fn logs_start_changes_and_end_with_share_of_the_talk_time() {
        let mut h = H::new().line("ms-teams.exe");
        h.quiet(5);
        h.talk(true, false, 50);
        let start = "[call] started in ms-teams.exe (found by someone speaking on the line) | on: mic voices | off: caller noise, accent";
        assert!(h.lines.iter().any(|l| l.starts_with(start)), "{:?}", h.lines);
        h.f = feats(true, "American male 2");
        h.talk(true, false, 50);
        assert!(h.lines.iter().any(|l| l.contains("accent changed: off -> on")));
        assert!(h.lines.iter().any(|l| l.contains("accent voice changed: off -> American male 2")));
        h.quiet(CALLER_GONE_SECS);
        let end: Vec<&String> = h.lines.iter().filter(|l| l.starts_with("[call] ended") || l.starts_with("[call] on the whole")).collect();
        assert!(end[0].starts_with("[call] ended in ms-teams.exe after 1 min 40 s of talk time"), "{}", end[0]);
        assert!(end[1].contains("on the whole call: mic voices"), "{}", end[1]);
        assert!(end[1].contains("on part of it: accent 50%"), "{}", end[1]);
        assert!(end[1].contains("off the whole call: caller noise"), "{}", end[1]);
        let s = h.t.take_summaries();
        assert!(s[0].features_pct.contains(&("accent".to_string(), 50)), "{:?}", s[0].features_pct);
        assert_eq!(s[0].switches.len(), 2);
    }

    #[test]
    fn ending_on_quit_sends_the_call_in_progress() {
        let mut h = H::new().line("eyeBeam.exe");
        h.talk(true, false, 25).quiet(10);
        assert!(!h.t.end("").is_empty());
        assert_eq!(h.durations(), [25]);
        assert!(h.t.end("").is_empty(), "nothing more");
    }

    fn line_run(l: &mut Line, apps: &[&str], secs: u32) -> Vec<CallEvent> {
        let apps: Vec<String> = apps.iter().map(|s| s.to_string()).collect();
        (0..secs).flat_map(|_| l.tick(&apps, None)).collect()
    }

    #[test]
    fn a_short_mic_use_is_not_a_line() {
        let mut l = Line::default();
        assert!(line_run(&mut l, &["ms-teams.exe"], START_AFTER_SECS - 1).is_empty());
        assert!(line_run(&mut l, &[], 10).is_empty());
        assert!(!l.open());
    }

    #[test]
    fn a_brief_mic_gap_does_not_hold_the_line() {
        let mut l = Line::default();
        line_run(&mut l, &["Zoom.exe"], 10);
        l.take_events();
        assert!(line_run(&mut l, &[], END_AFTER_SECS - 1).is_empty());
        line_run(&mut l, &["Zoom.exe"], 5);
        assert!(l.open());
        assert!(l.take_events().is_empty(), "not even a hold");
    }

    #[test]
    fn line_events_open_hold_resume_and_close_once_each() {
        let mut l = Line::default();
        line_run(&mut l, &["eyeBeam.exe"], START_AFTER_SECS - 1);
        assert!(l.take_events().is_empty(), "too short yet");
        line_run(&mut l, &["eyeBeam.exe"], 30);
        assert_eq!(l.take_events(), [CallEvent::Started { apps: vec!["eyeBeam.exe".into()] }]);
        line_run(&mut l, &[], 60);
        assert_eq!(l.take_events(), [CallEvent::Held]);
        assert!(l.held());
        line_run(&mut l, &["eyeBeam.exe"], 10);
        assert_eq!(l.take_events(), [CallEvent::Resumed]);
        line_run(&mut l, &[], HOLD_GRACE_SECS);
        assert_eq!(l.take_events(), [CallEvent::Held, CallEvent::Ended { secs: START_AFTER_SECS - 1 + 30 + 60 + 10 }]);
        assert!(!l.open());
    }

    #[test]
    fn another_app_taking_the_mic_during_a_hold_closes_the_line() {
        let mut l = Line::default();
        line_run(&mut l, &["eyeBeam.exe"], 20);
        line_run(&mut l, &[], 30);
        l.take_events();
        line_run(&mut l, &["ms-teams.exe"], START_AFTER_SECS + 1);
        let ev = l.take_events();
        assert!(matches!(ev[0], CallEvent::Ended { secs: 20 }), "{ev:?}");
        assert_eq!(ev[1], CallEvent::Started { apps: vec!["ms-teams.exe".into()] });
    }

    #[test]
    fn a_moments_mic_use_by_another_app_during_a_hold_keeps_the_line() {
        let mut l = Line::default();
        line_run(&mut l, &["eyeBeam.exe"], 20);
        line_run(&mut l, &[], 30);
        l.take_events();
        line_run(&mut l, &["SoundCheck.exe"], 1);
        line_run(&mut l, &[], 10);
        assert!(l.take_events().is_empty(), "no end, no resume");
        line_run(&mut l, &["eyeBeam.exe"], 5);
        assert_eq!(l.take_events(), [CallEvent::Resumed]);
    }

    #[test]
    fn the_call_app_is_a_softphone_first_and_never_ours() {
        let p = |v: &[(u32, &str)]| pick_call_app(&v.iter().map(|(i, n)| (*i, n.to_string())).collect::<Vec<_>>()).map(|(i, _)| i);
        assert_eq!(p(&[(5, "chrome.exe"), (9, "eyeBeam.exe")]), Some(9), "the softphone wins");
        assert_eq!(p(&[(3, "clearspeak-engine.exe"), (5, "Zoom.exe")]), Some(5), "never ours");
        assert_eq!(p(&[(3, "clearspeak-engine.exe")]), None);
        assert_eq!(p(&[]), None);
    }

    #[test]
    fn app_names_and_our_own_capture() {
        assert_eq!(app_name(r"C:#Program Files#WindowsApps#MSTeams#ms-teams.exe", false), "ms-teams.exe");
        assert_eq!(app_name("MSTeams_8wekyb3d8bbwe", true), "MSTeams");
        assert!(is_ours("clearspeak-engine.exe") && is_ours("clearnai-engine.exe") && !is_ours("Zoom.exe"));
    }
}
