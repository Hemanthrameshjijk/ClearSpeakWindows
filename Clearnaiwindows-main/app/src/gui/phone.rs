//! The Phone page: a softphone screen inside ClearSpeak. Six lines, dial pad, call / answer / hang up, hold,
//! transfer, record, conference, flash, redial, auto answer, auto conference, do not disturb, mute, speakerphone,
//! mic and speaker volume, call history, contacts and the phone (SIP) account.
//!
//! SCREEN ONLY for now: nothing here talks to a phone server. Calls are acted out on a timer (Calling -> Connected
//! after two seconds, "Test incoming call" rings a fictional number) so every button can be tried. The SIP engine
//! (plan: baresip in a `sip-phone` crate) plugs in behind `PhoneUi` later; the page then shows real calls.

use super::style::{self, button as btn};
use super::{icons, MainState, Message};
use iced::widget::{button, column, container, progress_bar, row, scrollable, slider, svg, text, text_input};
use iced::{Alignment, Border, Color, Element, Length, Theme};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const LINES: usize = 6;
/// An outgoing call "connects" this long after Call (screen-only stand-in for the far end answering).
const CONNECT_AFTER: Duration = Duration::from_secs(2);
const SIGN_IN_AFTER: Duration = Duration::from_secs(1);
const AUTO_ANSWER_AFTER: Duration = Duration::from_secs(1);
const NOTE_FOR: Duration = Duration::from_secs(3);
const HISTORY_MAX: usize = 50;
/// The number "Test incoming call" rings from: a reserved fictional number, never a real one.
const TEST_CALLER: &str = "+1 555 0100";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LineState {
    #[default]
    Idle,
    Calling,
    Ringing,
    Connected,
    Held,
}

#[derive(Debug, Clone, Default)]
pub struct Line {
    pub state: LineState,
    pub number: String,
    pub incoming: bool,
    /// When Calling / Ringing started.
    pub since: Option<Instant>,
    /// When the call was answered: the call timer counts from here.
    pub answered: Option<Instant>,
    pub recording: bool,
    pub in_conf: bool,
}

impl Line {
    fn talking(&self) -> bool {
        matches!(self.state, LineState::Connected | LineState::Held)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Outgoing,
    Incoming,
    Missed,
}

#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub number: String,
    pub direction: Direction,
    pub at_secs: u64,
    pub duration: Option<Duration>,
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Contact {
    pub name: String,
    pub number: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Side {
    #[default]
    History,
    Contacts,
    Account,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Transport {
    #[default]
    Udp,
    Tcp,
    Tls,
}

impl Transport {
    const ALL: [Transport; 3] = [Transport::Udp, Transport::Tcp, Transport::Tls];
    const fn label(self) -> &'static str {
        match self {
            Transport::Udp => "UDP",
            Transport::Tcp => "TCP",
            Transport::Tls => "TLS (encrypted)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Registration {
    #[default]
    SignedOut,
    SigningIn(Instant),
    SignedIn,
}

#[derive(Debug, Clone, Default)]
pub struct Account {
    pub display_name: String,
    pub user: String,
    pub server: String,
    pub password: String,
    pub transport: Transport,
    pub reg: Registration,
}

#[derive(Debug, Clone)]
pub enum PhoneMsg {
    DialInput(String),
    Key(char),
    Backspace,
    /// Call, or Answer when the line is ringing, or finish a transfer.
    CallOrAnswer,
    /// Hang up, or decline a ringing call.
    Hangup,
    SelectLine(usize),
    Hold,
    Transfer,
    Record,
    Conference,
    Flash,
    Redial,
    ToggleAutoAnswer,
    ToggleAutoConference,
    ToggleDnd,
    Mute,
    Speakerphone,
    MicVolume(f32),
    SpeakerVolume(f32),
    ShowSide(Side),
    ContactName(String),
    ContactNumber(String),
    AddContact,
    RemoveContact(usize),
    CallNumber(String),
    AccountName(String),
    AccountUser(String),
    AccountServer(String),
    AccountPassword(String),
    AccountTransport(Transport),
    SignIn,
    SignOut,
    TestIncoming,
}

/// Everything the Phone page shows. Lives in the window only (not saved yet).
#[derive(Debug, Clone)]
pub struct PhoneUi {
    pub dial: String,
    pub lines: [Line; LINES],
    pub active: usize,
    pub auto_answer: bool,
    pub auto_conference: bool,
    pub dnd: bool,
    pub muted: bool,
    pub speakerphone: bool,
    pub mic_volume: f32,
    pub speaker_volume: f32,
    pub transfer_mode: bool,
    pub last_dialed: Option<String>,
    pub history: Vec<HistoryEntry>,
    pub contacts: Vec<Contact>,
    pub new_contact_name: String,
    pub new_contact_number: String,
    pub side: Side,
    pub account: Account,
    pub note: Option<(String, Instant)>,
}

impl Default for PhoneUi {
    fn default() -> Self {
        Self {
            dial: String::new(),
            lines: Default::default(),
            active: 0,
            auto_answer: false,
            auto_conference: false,
            dnd: false,
            muted: false,
            speakerphone: false,
            mic_volume: 80.0,
            speaker_volume: 80.0,
            transfer_mode: false,
            last_dialed: None,
            history: Vec::new(),
            contacts: Vec::new(),
            new_contact_name: String::new(),
            new_contact_number: String::new(),
            side: Side::History,
            account: Account::default(),
            note: None,
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl PhoneUi {
    pub fn update(&mut self, msg: PhoneMsg) {
        self.update_at(msg, Instant::now());
    }

    /// Moves calls along: Calling -> Connected, auto answer, signing in, and clears old notes. Called every Tick.
    pub fn tick(&mut self) {
        self.tick_at(Instant::now());
    }

    fn say(&mut self, note: impl Into<String>, now: Instant) {
        self.note = Some((note.into(), now));
    }

    pub fn update_at(&mut self, msg: PhoneMsg, now: Instant) {
        use PhoneMsg::*;
        let a = self.active;
        match msg {
            DialInput(s) => self.dial = s.chars().take(64).collect(),
            Key(c) => {
                if self.lines[a].state == LineState::Connected && !self.transfer_mode {
                    self.say(format!("Tone {c} sent"), now);
                } else if self.dial.chars().count() < 64 {
                    self.dial.push(c);
                }
            }
            Backspace => {
                self.dial.pop();
            }
            CallOrAnswer => self.call_or_answer(now),
            Hangup => self.hang_up(a, now),
            SelectLine(i) => self.select_line(i),
            Hold => match self.lines[a].state {
                LineState::Connected => {
                    self.lines[a].state = LineState::Held;
                    self.say(format!("Line {} on hold", a + 1), now);
                }
                LineState::Held => {
                    self.hold_others(a);
                    self.lines[a].state = LineState::Connected;
                    self.say(format!("Line {} back on", a + 1), now);
                }
                _ => self.say("Hold works during a call", now),
            },
            Transfer => {
                if self.lines[a].talking() {
                    self.transfer_mode = !self.transfer_mode;
                    self.dial.clear();
                    if self.transfer_mode {
                        self.say("Type the number to transfer to, then press Transfer", now);
                    }
                } else {
                    self.say("Transfer works during a call", now);
                }
            }
            Record => {
                if self.lines[a].talking() {
                    let on = !self.lines[a].recording;
                    self.lines[a].recording = on;
                    self.say(if on { "Recording this call" } else { "Recording stopped" }, now);
                } else {
                    self.say("Record works during a call", now);
                }
            }
            Conference => self.conference(now),
            Flash => {
                if self.lines[a].talking() {
                    self.say("Flash sent", now);
                } else {
                    self.say("Flash works during a call", now);
                }
            }
            Redial => match self.last_dialed.clone() {
                Some(n) => {
                    self.dial = n;
                    self.call_or_answer(now);
                }
                None => self.say("Nothing to redial yet", now),
            },
            ToggleAutoAnswer => self.auto_answer = !self.auto_answer,
            ToggleAutoConference => self.auto_conference = !self.auto_conference,
            ToggleDnd => self.dnd = !self.dnd,
            Mute => self.muted = !self.muted,
            Speakerphone => self.speakerphone = !self.speakerphone,
            MicVolume(v) => self.mic_volume = v.clamp(0.0, 100.0),
            SpeakerVolume(v) => self.speaker_volume = v.clamp(0.0, 100.0),
            ShowSide(s) => self.side = s,
            ContactName(s) => self.new_contact_name = s,
            ContactNumber(s) => self.new_contact_number = s,
            AddContact => {
                let (name, number) = (self.new_contact_name.trim().to_string(), self.new_contact_number.trim().to_string());
                if name.is_empty() || number.is_empty() {
                    self.say("Type a name and a number", now);
                } else {
                    self.contacts.push(Contact { name, number });
                    self.contacts.sort_by_key(|c| c.name.to_lowercase());
                    self.new_contact_name.clear();
                    self.new_contact_number.clear();
                }
            }
            RemoveContact(i) => {
                if i < self.contacts.len() {
                    self.contacts.remove(i);
                }
            }
            CallNumber(n) => {
                self.transfer_mode = false;
                self.dial = n;
                self.call_or_answer(now);
            }
            AccountName(s) => self.account.display_name = s,
            AccountUser(s) => self.account.user = s,
            AccountServer(s) => self.account.server = s,
            AccountPassword(s) => self.account.password = s,
            AccountTransport(t) => self.account.transport = t,
            SignIn => {
                if self.account.user.trim().is_empty() || self.account.server.trim().is_empty() {
                    self.say("Type the username and the server first", now);
                } else {
                    self.account.reg = Registration::SigningIn(now);
                }
            }
            SignOut => self.account.reg = Registration::SignedOut,
            TestIncoming => self.incoming(TEST_CALLER, now),
        }
    }

    pub fn tick_at(&mut self, now: Instant) {
        let mut answer = Vec::new();
        for (i, l) in self.lines.iter_mut().enumerate() {
            let waited = l.since.map(|s| now.saturating_duration_since(s)).unwrap_or_default();
            match l.state {
                LineState::Calling if waited >= CONNECT_AFTER => {
                    l.state = LineState::Connected;
                    l.answered = Some(now);
                }
                LineState::Ringing if self.auto_answer && waited >= AUTO_ANSWER_AFTER => answer.push(i),
                _ => {}
            }
        }
        for i in answer {
            self.answer(i, now);
        }
        if let Registration::SigningIn(t) = self.account.reg {
            if now.saturating_duration_since(t) >= SIGN_IN_AFTER {
                self.account.reg = Registration::SignedIn;
            }
        }
        if self.note.as_ref().is_some_and(|(_, t)| now.saturating_duration_since(*t) >= NOTE_FOR) {
            self.note = None;
        }
    }

    fn free_line(&self) -> Option<usize> {
        if self.lines[self.active].state == LineState::Idle {
            Some(self.active)
        } else {
            self.lines.iter().position(|l| l.state == LineState::Idle)
        }
    }

    /// Puts every connected line except `keep` on hold (one conversation at a time, like a desk phone).
    fn hold_others(&mut self, keep: usize) {
        let keep_conf = self.lines[keep].in_conf;
        for (i, l) in self.lines.iter_mut().enumerate() {
            if i != keep && l.state == LineState::Connected && !(keep_conf && l.in_conf) {
                l.state = LineState::Held;
            }
        }
    }

    fn call_or_answer(&mut self, now: Instant) {
        let a = self.active;
        if self.lines[a].state == LineState::Ringing {
            self.answer(a, now);
            return;
        }
        let number = self.dial.trim().to_string();
        if self.transfer_mode && self.lines[a].talking() {
            if number.is_empty() {
                self.say("Type the number to transfer to", now);
                return;
            }
            self.end_line(a, Some(format!("Transferred to {number}")), now);
            self.transfer_mode = false;
            self.dial.clear();
            self.say(format!("Transferred to {number}"), now);
            return;
        }
        if number.is_empty() {
            self.say("Type a number first", now);
            return;
        }
        let Some(free) = self.free_line() else {
            self.say(format!("All {LINES} lines are busy"), now);
            return;
        };
        self.hold_others(free);
        self.lines[free] = Line { state: LineState::Calling, number: number.clone(), since: Some(now), ..Default::default() };
        self.active = free;
        self.last_dialed = Some(number);
        self.dial.clear();
    }

    fn answer(&mut self, i: usize, now: Instant) {
        let others_talking = self.lines.iter().enumerate().any(|(j, l)| j != i && l.talking());
        if self.auto_conference && others_talking {
            for l in self.lines.iter_mut().filter(|l| l.talking()) {
                l.state = LineState::Connected;
                l.in_conf = true;
            }
            self.lines[i].in_conf = true;
        } else {
            self.hold_others(i);
        }
        let l = &mut self.lines[i];
        l.state = LineState::Connected;
        l.answered = Some(now);
        self.active = i;
    }

    /// Ends line `i` and writes it to the history.
    fn end_line(&mut self, i: usize, note: Option<String>, now: Instant) {
        let l = std::mem::take(&mut self.lines[i]);
        let direction = match (l.incoming, l.answered) {
            (true, None) => Direction::Missed,
            (true, Some(_)) => Direction::Incoming,
            (false, _) => Direction::Outgoing,
        };
        self.history.insert(
            0,
            HistoryEntry {
                number: l.number,
                direction,
                at_secs: now_secs(),
                duration: l.answered.map(|t| now.saturating_duration_since(t)),
                note,
            },
        );
        self.history.truncate(HISTORY_MAX);
        if l.in_conf && self.lines.iter().filter(|x| x.in_conf).count() < 2 {
            for x in self.lines.iter_mut() {
                x.in_conf = false;
            }
        }
    }

    fn hang_up(&mut self, i: usize, now: Instant) {
        match self.lines[i].state {
            LineState::Idle => self.say("No call on this line", now),
            LineState::Ringing => self.end_line(i, Some("Declined".into()), now),
            LineState::Calling => self.end_line(i, Some("Cancelled".into()), now),
            _ => self.end_line(i, None, now),
        }
        self.transfer_mode = false;
    }

    fn select_line(&mut self, i: usize) {
        if i >= LINES || i == self.active {
            return;
        }
        let a = self.active;
        if self.lines[a].state == LineState::Connected && !(self.lines[a].in_conf && self.lines[i].in_conf) {
            self.lines[a].state = LineState::Held;
        }
        self.transfer_mode = false;
        self.active = i;
        if self.lines[i].state == LineState::Held {
            self.hold_others(i);
            self.lines[i].state = LineState::Connected;
        }
    }

    fn conference(&mut self, now: Instant) {
        let n = self.lines.iter().filter(|l| l.talking()).count();
        if n < 2 {
            self.say("Conference needs two calls: dial a second line, then press Conference", now);
            return;
        }
        for l in self.lines.iter_mut().filter(|l| l.talking()) {
            l.state = LineState::Connected;
            l.in_conf = true;
        }
        self.say(format!("Conference: {n} calls joined"), now);
    }

    fn incoming(&mut self, number: &str, now: Instant) {
        let missed = |s: &mut Self, why: &str| {
            s.history.insert(
                0,
                HistoryEntry { number: number.to_string(), direction: Direction::Missed, at_secs: now_secs(), duration: None, note: Some(why.into()) },
            );
            s.history.truncate(HISTORY_MAX);
        };
        if self.dnd {
            missed(self, "Do not disturb");
            self.say(format!("Missed a call from {number} (Do not disturb)"), now);
            return;
        }
        let Some(free) = self.lines.iter().position(|l| l.state == LineState::Idle) else {
            missed(self, "All lines busy");
            return;
        };
        self.lines[free] = Line { state: LineState::Ringing, number: number.to_string(), incoming: true, since: Some(now), ..Default::default() };
        if self.lines[self.active].state == LineState::Idle {
            self.active = free;
        }
        self.say(format!("Incoming call on line {}", free + 1), now);
    }

    /// (status line, main line, flags) for the display at the top of the phone.
    fn display(&self, now: Instant) -> (String, String, String) {
        let l = &self.lines[self.active];
        let timer = l.answered.map(|t| clock(now.saturating_duration_since(t))).unwrap_or_default();
        let (status, main) = match l.state {
            LineState::Idle if self.dial.is_empty() => (
                "Ready".to_string(),
                match self.account.reg {
                    Registration::SignedIn => format!("Your username is: {}", self.account.user),
                    Registration::SigningIn(_) => "Signing in\u{2026}".to_string(),
                    Registration::SignedOut => "Not signed in".to_string(),
                },
            ),
            LineState::Idle => ("Dialing".to_string(), self.dial.clone()),
            LineState::Calling => ("Calling\u{2026}".to_string(), l.number.clone()),
            LineState::Ringing => ("Incoming call".to_string(), l.number.clone()),
            LineState::Connected if self.transfer_mode => (format!("Transfer {} to", l.number), if self.dial.is_empty() { "\u{2026}".into() } else { self.dial.clone() }),
            LineState::Connected if l.in_conf => (format!("Conference \u{00B7} {timer}"), l.number.clone()),
            LineState::Connected => (format!("Connected \u{00B7} {timer}"), l.number.clone()),
            LineState::Held => (format!("On hold \u{00B7} {timer}"), l.number.clone()),
        };
        let mut flags: Vec<&str> = Vec::new();
        if l.recording {
            flags.push("REC");
        }
        if self.muted {
            flags.push("Muted");
        }
        if self.speakerphone {
            flags.push("Speaker");
        }
        if self.auto_answer {
            flags.push("Auto answer");
        }
        if self.auto_conference {
            flags.push("Auto conference");
        }
        if self.dnd {
            flags.push("Do not disturb");
        }
        (format!("Line {} \u{00B7} {status}", self.active + 1), main, flags.join("  \u{00B7}  "))
    }
}

/// 01:23 or 1:02:03.
pub fn clock(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

fn when(now: u64, then: u64) -> String {
    let d = now.saturating_sub(then);
    match d {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", d / 60),
        3600..=86_399 => format!("{} h ago", d / 3600),
        _ => format!("{} d ago", d / 86_400),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The page
// ---------------------------------------------------------------------------------------------------------------

fn m(p: PhoneMsg) -> Message {
    Message::Phone(p)
}

fn bold() -> iced::Font {
    iced::Font { weight: iced::font::Weight::Bold, ..iced::Font::DEFAULT }
}

fn glyph<'a>(bytes: &'static [u8], size: f32, color: Color) -> Element<'a, Message> {
    svg(svg::Handle::from_memory(bytes)).width(size).height(size).style(move |_, _| svg::Style { color: Some(color) }).into()
}

const GREEN: Color = Color::from_rgb(0x15 as f32 / 255.0, 0x93 as f32 / 255.0, 0x6D as f32 / 255.0);
const RED: Color = Color::from_rgb(0xC2 as f32 / 255.0, 0x41 as f32 / 255.0, 0x4F as f32 / 255.0);

fn filled(color: Color) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |theme, status| {
        let t = style::tokens(theme);
        let bg = match status {
            button::Status::Disabled => t.line,
            button::Status::Hovered | button::Status::Pressed => Color { a: 0.85, ..color },
            _ => color,
        };
        button::Style {
            background: Some(bg.into()),
            text_color: if matches!(status, button::Status::Disabled) { t.muted } else { Color::WHITE },
            border: Border { radius: 12.0.into(), ..Default::default() },
            ..Default::default()
        }
    }
}

/// A function key (Hold, Transfer, ...): lit when `on`.
fn fkey<'a>(label: &'a str, on: bool, msg: PhoneMsg) -> Element<'a, Message> {
    btn(container(text(label).size(12).font(bold())).center_x(Length::Fill))
        .width(Length::Fill)
        .padding([9, 2])
        .on_press(m(msg))
        .style(style::tile(on))
        .into()
}

const KEYS: [(char, &str); 12] = [
    ('1', " "),
    ('2', "ABC"),
    ('3', "DEF"),
    ('4', "GHI"),
    ('5', "JKL"),
    ('6', "MNO"),
    ('7', "PQRS"),
    ('8', "TUV"),
    ('9', "WXYZ"),
    ('*', " "),
    ('0', "+"),
    ('#', " "),
];

pub fn phone_tab<'a>(state: &'a MainState, wide: bool) -> Element<'a, Message> {
    let t = style::tokens_for(state.settings.theme_dark);
    let p = &state.phone;
    let now = Instant::now();
    let active = &p.lines[p.active];

    // Display.
    let (status, main, flags) = p.display(now);
    let mut screen = column![
        text(status).size(13).color(t.muted_strong),
        text(main).size(24).font(bold()).color(t.text),
        text(if flags.is_empty() { " ".to_string() } else { flags }).size(12).color(t.primary),
    ]
    .spacing(6);
    if let Some((note, _)) = &p.note {
        screen = screen.push(text(note.as_str()).size(12).color(t.warning));
    }
    let screen = container(screen).padding(16).width(Length::Fill).style(move |_| container::Style {
        background: Some(t.primary_soft.into()),
        border: Border { color: t.primary, width: 1.0, radius: 12.0.into() },
        ..Default::default()
    });

    // Lines 1-6.
    let mut lines = row![].spacing(6);
    for (i, l) in p.lines.iter().enumerate() {
        let dot = match l.state {
            LineState::Idle => t.line_strong,
            LineState::Calling => t.primary,
            LineState::Ringing | LineState::Held => t.warning,
            LineState::Connected => t.success,
        };
        let content = column![
            text(format!("{}", i + 1)).size(14).font(bold()),
            container(text("")).width(18).height(4).style(move |_| container::Style {
                background: Some(dot.into()),
                border: Border { radius: 2.0.into(), ..Default::default() },
                ..Default::default()
            }),
        ]
        .spacing(4)
        .align_x(Alignment::Center);
        lines = lines.push(
            btn(container(content).center_x(Length::Fill)).width(Length::Fill).padding([6, 0]).on_press(m(PhoneMsg::SelectLine(i))).style(style::tile(i == p.active)),
        );
    }

    // Function keys.
    let keys1 = row![
        fkey("Transfer", p.transfer_mode, PhoneMsg::Transfer),
        fkey("Hold", active.state == LineState::Held, PhoneMsg::Hold),
        fkey("Record", active.recording, PhoneMsg::Record),
        fkey("Conference", active.in_conf, PhoneMsg::Conference),
    ]
    .spacing(6);
    let keys2 = row![
        fkey("Auto answer", p.auto_answer, PhoneMsg::ToggleAutoAnswer),
        fkey("Auto conf", p.auto_conference, PhoneMsg::ToggleAutoConference),
        fkey("DND", p.dnd, PhoneMsg::ToggleDnd),
    ]
    .spacing(6);

    // Number field.
    let dial_field = row![
        text_input("Type a number or name@server", &p.dial)
            .on_input(|s| m(PhoneMsg::DialInput(s)))
            .on_submit(m(PhoneMsg::CallOrAnswer))
            .padding([10, 12])
            .size(15),
        btn(text("\u{232B}").size(16)).padding([8, 14]).on_press_maybe((!p.dial.is_empty()).then(|| m(PhoneMsg::Backspace))).style(style::outline),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    // Dial pad.
    let mut pad = column![].spacing(8);
    for chunk in KEYS.chunks(3) {
        let mut r = row![].spacing(8);
        for &(c, letters) in chunk {
            let face = column![text(c.to_string()).size(20).font(bold()), text(letters).size(9).color(t.muted)].spacing(0).align_x(Alignment::Center);
            r = r.push(btn(container(face).center_x(Length::Fill)).width(Length::Fill).padding([6, 0]).on_press(m(PhoneMsg::Key(c))).style(style::outline));
        }
        pad = pad.push(r);
    }

    // Call / hang up.
    let ringing = active.state == LineState::Ringing;
    let call_label = if ringing {
        "Answer"
    } else if p.transfer_mode {
        "Transfer"
    } else {
        "Call"
    };
    let hang_label = if ringing { "Decline" } else { "Hang up" };
    let call_btn = btn(container(row![glyph(icons::PHONE, 17.0, Color::WHITE), text(call_label).size(15).font(bold())].spacing(8).align_y(Alignment::Center)).center_x(Length::Fill))
        .width(Length::Fill)
        .padding([12, 0])
        .on_press(m(PhoneMsg::CallOrAnswer))
        .style(filled(GREEN));
    let hang_btn = btn(container(row![glyph(icons::CLOSE, 17.0, Color::WHITE), text(hang_label).size(15).font(bold())].spacing(8).align_y(Alignment::Center)).center_x(Length::Fill))
        .width(Length::Fill)
        .padding([12, 0])
        .on_press_maybe((active.state != LineState::Idle).then(|| m(PhoneMsg::Hangup)))
        .style(filled(RED));
    let call_row = row![call_btn, hang_btn].spacing(10);

    let small_keys = row![
        fkey("Mute", p.muted, PhoneMsg::Mute),
        fkey("Speaker", p.speakerphone, PhoneMsg::Speakerphone),
        fkey("Flash", false, PhoneMsg::Flash),
        fkey("Redial", false, PhoneMsg::Redial),
    ]
    .spacing(6);

    // Volumes.
    let mic_level = if p.muted { 0.0 } else { state.level.clamp(0.0, 1.0) };
    let volumes = column![
        row![
            glyph(icons::MIC, 16.0, t.muted_strong),
            text("Mic").size(13).width(Length::Fixed(56.0)),
            slider(0.0..=100.0, p.mic_volume, |v| m(PhoneMsg::MicVolume(v))).step(1.0_f32).width(Length::Fill),
            progress_bar(0.0..=1.0, mic_level).length(Length::Fixed(56.0)).girth(Length::Fixed(6.0)).style(style::meter),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
        row![
            glyph(icons::SPEAKER, 16.0, t.muted_strong),
            text("Speaker").size(13).width(Length::Fixed(56.0)),
            slider(0.0..=100.0, p.speaker_volume, |v| m(PhoneMsg::SpeakerVolume(v))).step(1.0_f32).width(Length::Fill),
            text(format!("{:.0}%", p.speaker_volume)).size(12).color(t.muted).width(Length::Fixed(56.0)),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
    ]
    .spacing(10);

    let phone = container(column![screen, lines, keys1, keys2, dial_field, pad, call_row, small_keys, volumes].spacing(12))
        .padding(20)
        .width(Length::Fill)
        .style(style::card);

    let side = side_panel(state, &t);

    let preview = container(
        row![
            text("Preview: this is the phone screen only. No real calls are made yet: a call \"connects\" after two seconds so every button can be tried.")
                .size(13)
                .color(t.muted_strong)
                .width(Length::Fill),
            btn(text("Test incoming call").size(13)).padding([6, 14]).on_press(m(PhoneMsg::TestIncoming)).style(style::outline),
        ]
        .spacing(12)
        .align_y(Alignment::Center),
    )
    .padding(12)
    .width(Length::Fill)
    .style(style::soft_box);

    let body: Element<'a, Message> = if wide {
        row![container(phone).width(Length::Fixed(420.0)), container(side).width(Length::Fill)].spacing(18).into()
    } else {
        column![phone, side].spacing(18).into()
    };
    scrollable(column![preview, body].spacing(18).padding(iced::Padding { top: 0.0, right: 14.0, bottom: 0.0, left: 0.0 })).into()
}

fn side_panel<'a>(state: &'a MainState, t: &style::Tokens) -> Element<'a, Message> {
    let p = &state.phone;
    let tabs = row![
        fkey("History", p.side == Side::History, PhoneMsg::ShowSide(Side::History)),
        fkey("Contacts", p.side == Side::Contacts, PhoneMsg::ShowSide(Side::Contacts)),
        fkey("Account", p.side == Side::Account, PhoneMsg::ShowSide(Side::Account)),
    ]
    .spacing(6);
    let body: Element<'a, Message> = match p.side {
        Side::History => history(p, t),
        Side::Contacts => contacts(p, t),
        Side::Account => account(p, t),
    };
    container(column![tabs, body].spacing(16)).padding(20).width(Length::Fill).style(style::card).into()
}

fn history<'a>(p: &'a PhoneUi, t: &style::Tokens) -> Element<'a, Message> {
    if p.history.is_empty() {
        return text("No calls yet.").size(13).color(t.muted).into();
    }
    let now = now_secs();
    let mut col = column![].spacing(10);
    for h in p.history.iter().take(30) {
        let (mark, color) = match h.direction {
            Direction::Outgoing => ("\u{2197} Out", t.primary),
            Direction::Incoming => ("\u{2199} In", t.success),
            Direction::Missed => ("\u{2715} Missed", t.danger),
        };
        let mut detail = vec![when(now, h.at_secs)];
        if let Some(d) = h.duration {
            detail.push(clock(d));
        }
        if let Some(n) = &h.note {
            detail.push(n.clone());
        }
        col = col.push(
            row![
                text(mark).size(12).font(bold()).color(color).width(Length::Fixed(76.0)),
                column![text(h.number.as_str()).size(14), text(detail.join("  \u{00B7}  ")).size(12).color(t.muted)].spacing(2).width(Length::Fill),
                btn(text("Call").size(12)).padding([4, 12]).on_press(m(PhoneMsg::CallNumber(h.number.clone()))).style(style::outline),
            ]
            .spacing(10)
            .align_y(Alignment::Center),
        );
    }
    col.into()
}

fn contacts<'a>(p: &'a PhoneUi, t: &style::Tokens) -> Element<'a, Message> {
    let add = row![
        text_input("Name", &p.new_contact_name).on_input(|s| m(PhoneMsg::ContactName(s))).padding([8, 10]).size(13),
        text_input("Number", &p.new_contact_number).on_input(|s| m(PhoneMsg::ContactNumber(s))).on_submit(m(PhoneMsg::AddContact)).padding([8, 10]).size(13),
        btn(text("Add").size(13)).padding([7, 16]).on_press(m(PhoneMsg::AddContact)).style(style::primary),
    ]
    .spacing(8)
    .align_y(Alignment::Center);
    let mut col = column![add].spacing(10);
    if p.contacts.is_empty() {
        col = col.push(text("No contacts yet. Add a name and number above.").size(13).color(t.muted));
    }
    for (i, c) in p.contacts.iter().enumerate() {
        col = col.push(
            row![
                column![text(c.name.as_str()).size(14).font(bold()), text(c.number.as_str()).size(12).color(t.muted)].spacing(2).width(Length::Fill),
                btn(text("Call").size(12)).padding([4, 12]).on_press(m(PhoneMsg::CallNumber(c.number.clone()))).style(style::outline),
                btn(text("Remove").size(12)).padding([4, 10]).on_press(m(PhoneMsg::RemoveContact(i))).style(style::text_button),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        );
    }
    col.into()
}

fn account<'a>(p: &'a PhoneUi, t: &style::Tokens) -> Element<'a, Message> {
    let a = &p.account;
    let field = |label: &'a str, ph: &'a str, value: &'a str, secure: bool, msg: fn(String) -> PhoneMsg| -> Element<'a, Message> {
        row![
            text(label).size(13).width(Length::Fixed(110.0)),
            text_input(ph, value).on_input(move |s| m(msg(s))).secure(secure).padding([8, 10]).size(13),
        ]
        .spacing(10)
        .align_y(Alignment::Center)
        .into()
    };
    let mut transports = row![text("Transport").size(13).width(Length::Fixed(110.0))].spacing(6).align_y(Alignment::Center);
    for tr in Transport::ALL {
        transports = transports.push(btn(text(tr.label()).size(12)).padding([6, 12]).on_press(m(PhoneMsg::AccountTransport(tr))).style(style::tile(a.transport == tr)));
    }
    let (state_text, color) = match a.reg {
        Registration::SignedIn => (format!("Signed in as {}@{}", a.user, a.server), t.success),
        Registration::SigningIn(_) => ("Signing in\u{2026}".to_string(), t.warning),
        Registration::SignedOut => ("Not signed in".to_string(), t.muted),
    };
    let action = match a.reg {
        Registration::SignedOut => btn(text("Sign in").size(13)).padding([7, 18]).on_press(m(PhoneMsg::SignIn)).style(style::primary),
        _ => btn(text("Sign out").size(13)).padding([7, 18]).on_press(m(PhoneMsg::SignOut)).style(style::outline),
    };
    column![
        field("Display name", "Shown to the people you call", &a.display_name, false, PhoneMsg::AccountName),
        field("Username", "Extension or SIP user, e.g. 1001", &a.user, false, PhoneMsg::AccountUser),
        field("Server", "pbx.example.com or 10.0.0.5:5060", &a.server, false, PhoneMsg::AccountServer),
        field("Password", "SIP password", &a.password, true, PhoneMsg::AccountPassword),
        transports,
        row![text(state_text).size(13).color(color).width(Length::Fill), action].spacing(10).align_y(Alignment::Center),
        text("Not saved yet: this preview forgets the account when ClearSpeak closes.").size(12).color(t.muted),
    ]
    .spacing(12)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dial(p: &mut PhoneUi, n: &str, now: Instant) {
        p.update_at(PhoneMsg::DialInput(n.into()), now);
        p.update_at(PhoneMsg::CallOrAnswer, now);
    }

    #[test]
    fn a_call_connects_then_hangs_up_into_history() {
        let t0 = Instant::now();
        let mut p = PhoneUi::default();
        dial(&mut p, "1001", t0);
        assert_eq!(p.lines[0].state, LineState::Calling);
        p.tick_at(t0 + CONNECT_AFTER);
        assert_eq!(p.lines[0].state, LineState::Connected);
        p.update_at(PhoneMsg::Hangup, t0 + Duration::from_secs(10));
        assert_eq!(p.lines[0].state, LineState::Idle);
        assert_eq!(p.history[0].direction, Direction::Outgoing);
        assert_eq!(p.history[0].duration, Some(Duration::from_secs(8)));
        assert_eq!(p.last_dialed.as_deref(), Some("1001"));
    }

    #[test]
    fn a_second_call_holds_the_first_and_conference_joins_them() {
        let t0 = Instant::now();
        let mut p = PhoneUi::default();
        dial(&mut p, "1001", t0);
        p.tick_at(t0 + CONNECT_AFTER);
        dial(&mut p, "1002", t0 + CONNECT_AFTER);
        assert_eq!(p.lines[0].state, LineState::Held);
        assert_eq!(p.active, 1);
        p.tick_at(t0 + CONNECT_AFTER * 2);
        p.update_at(PhoneMsg::Conference, t0 + CONNECT_AFTER * 2);
        assert!(p.lines[0].in_conf && p.lines[1].in_conf);
        assert_eq!(p.lines[0].state, LineState::Connected);
        p.update_at(PhoneMsg::Hangup, t0 + CONNECT_AFTER * 3);
        assert!(!p.lines[0].in_conf, "one call left is no longer a conference");
    }

    #[test]
    fn transfer_ends_the_line_with_a_note() {
        let t0 = Instant::now();
        let mut p = PhoneUi::default();
        dial(&mut p, "1001", t0);
        p.tick_at(t0 + CONNECT_AFTER);
        p.update_at(PhoneMsg::Transfer, t0 + CONNECT_AFTER);
        p.update_at(PhoneMsg::Key('2'), t0 + CONNECT_AFTER);
        assert_eq!(p.dial, "2", "keys type the transfer number, not tones");
        p.update_at(PhoneMsg::CallOrAnswer, t0 + CONNECT_AFTER);
        assert_eq!(p.lines[0].state, LineState::Idle);
        assert_eq!(p.history[0].note.as_deref(), Some("Transferred to 2"));
    }

    #[test]
    fn dnd_misses_and_auto_answer_answers() {
        let t0 = Instant::now();
        let mut p = PhoneUi { dnd: true, ..Default::default() };
        p.update_at(PhoneMsg::TestIncoming, t0);
        assert_eq!(p.history[0].direction, Direction::Missed);
        assert!(p.lines.iter().all(|l| l.state == LineState::Idle));

        let mut p = PhoneUi { auto_answer: true, ..Default::default() };
        p.update_at(PhoneMsg::TestIncoming, t0);
        assert_eq!(p.lines[0].state, LineState::Ringing);
        p.tick_at(t0 + AUTO_ANSWER_AFTER);
        assert_eq!(p.lines[0].state, LineState::Connected);
    }

    #[test]
    fn switching_lines_holds_and_resumes() {
        let t0 = Instant::now();
        let mut p = PhoneUi::default();
        dial(&mut p, "1001", t0);
        p.tick_at(t0 + CONNECT_AFTER);
        p.update_at(PhoneMsg::SelectLine(3), t0);
        assert_eq!(p.lines[0].state, LineState::Held);
        p.update_at(PhoneMsg::SelectLine(0), t0);
        assert_eq!(p.lines[0].state, LineState::Connected);
    }

    #[test]
    fn clock_formats() {
        assert_eq!(clock(Duration::from_secs(83)), "01:23");
        assert_eq!(clock(Duration::from_secs(3723)), "1:02:03");
    }
}
