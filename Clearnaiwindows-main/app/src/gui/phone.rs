//! The Phone page: ClearSpeak's built-in softphone. Six lines, dial pad, call / answer / hang up, hold, transfer,
//! record, conference, flash, redial, auto answer, auto conference, do not disturb, mute, mic and speaker volume,
//! call history, contacts and the phone (SIP) account.
//!
//! The phone itself runs in the engine (`phone_host`, crate `sip_phone`), so calls go on with this window closed.
//! This page sends it commands (`ClientMsg::Phone`) and shows the snapshot the engine reports every 250 ms.

use super::style::{self, button as btn};
use super::{icons, MainState, Message};
use iced::widget::{button, column, container, progress_bar, row, scrollable, slider, svg, text, text_input, toggler};
use iced::{Alignment, Border, Color, Element, Length, Theme};
use sip_phone::{Command, Direction, LineState, RegState, Snapshot, Transport, LINES};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const NOTE_FOR: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Side {
    #[default]
    History,
    Contacts,
    Account,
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
    ToggleAccentOnCalls(bool),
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
    AccountAuthUser(String),
    AccountServer(String),
    AccountPassword(String),
    AccountTransport(Transport),
    SignIn,
    SignOut,

    // The phone card (softphone view of the small window), its panel, sheets and pages.
    /// Switch the small window between the voice card and the phone card.
    ToggleView,
    /// Show / hide the Calls & contacts panel beside the phone card.
    TogglePanel,
    PanelTab(PanelTab),
    Search(String),
    Filter(Filter),
    SeeAll,
    OpenSheet(Sheet),
    CloseSheet,
    /// Answer / decline the call ringing on this line.
    Answer(usize),
    Decline(usize),
    TransferTo(String),
    /// From the contacts during a call: the transfer sheet with this number filled in.
    QuickTransfer(String),
    TransferNow,
    /// Attended transfer: call the colleague first, then complete or cancel.
    TalkFirst,
    CompleteTransfer,
    CancelConsult,
    /// The Call ended screen: back to the dial pad now.
    NextCall,
    Retry,
    ShowPage(Page),
    TogglePopup(bool),
    TestMic,
    PlayTest,
    /// The pop-up: open the phone card / close the pop-up.
    ExpandPopup,
    DismissPopup,
    ContactGroup(String),
    AccountOpus(bool),
    ToggleSipOpen,
    SaveLiveForm,
    /// The settings page's "Admin settings": the password sheet, then the admin page.
    AdminSettings,
    LockAdmin,
    ToggleDark,
}

/// The phone card's screens besides the phone itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Page {
    #[default]
    Phone,
    Settings,
    Admin,
}

/// A sheet sliding up over the phone card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Sheet {
    #[default]
    None,
    Accent,
    Transfer,
    Keypad,
    More,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PanelTab {
    #[default]
    History,
    Contacts,
    Form,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Filter {
    #[default]
    All,
    Answered,
    Missed,
    Outgoing,
}

impl Filter {
    pub const ALL: [Filter; 4] = [Filter::All, Filter::Answered, Filter::Missed, Filter::Outgoing];
    pub fn label(self) -> &'static str {
        match self {
            Filter::All => "All",
            Filter::Answered => "Answered",
            Filter::Missed => "Missed",
            Filter::Outgoing => "Outgoing",
        }
    }
    /// Missed takes the declined calls too.
    pub fn keeps(self, d: Direction) -> bool {
        match self {
            Filter::All => true,
            Filter::Answered => d == Direction::Incoming,
            Filter::Missed => matches!(d, Direction::Missed | Direction::Declined),
            Filter::Outgoing => d == Direction::Outgoing,
        }
    }
}

impl PhoneMsg {
    /// Messages that change the window's shape (the caller resizes and places it after).
    pub fn changes_shape(&self) -> bool {
        matches!(self, PhoneMsg::ToggleView | PhoneMsg::TogglePanel | PhoneMsg::ExpandPopup | PhoneMsg::DismissPopup)
    }
}

/// How long the Call ended screen stays before the dial pad comes back.
pub const ENDED_FOR: Duration = Duration::from_secs(5);
/// "Test mic" shows the level this long.
pub const MIC_TEST_FOR: Duration = Duration::from_secs(6);

/// What only the window keeps: the number being typed, the line in front, the account form.
#[derive(Debug, Clone, Default)]
pub struct PhoneUi {
    pub dial: String,
    pub active: usize,
    pub transfer_mode: bool,
    pub side: Side,
    pub new_contact_name: String,
    pub new_contact_number: String,
    /// The account form (password in clear while typed; saved encrypted).
    pub account: sip_phone::Account,
    pub last_dialed: Option<String>,
    /// The engine's last snapshot.
    pub snap: Snapshot,
    /// The engine's last note number already shown, and the note on screen now.
    note_seen: u64,
    pub note: Option<(String, Instant)>,
    /// Slider positions (percent).
    pub mic_volume: f32,
    pub speaker_volume: f32,

    // The phone card.
    pub page: Page,
    pub sheet: Sheet,
    pub transfer_to: String,
    pub panel_tab: PanelTab,
    pub search: String,
    pub filter: Filter,
    /// History shows every call instead of today's.
    pub see_all: bool,
    /// The call that just ended (for the Call ended screen / the pop-up) and when.
    pub ended: Option<(sip_phone::CallRecord, Instant)>,
    /// The next history id not yet seen (None before the first snapshot).
    history_next: Option<u64>,
    /// A call started ringing since the window last looked (taken by `gui::update`).
    pub ring_started: bool,
    was_ringing: bool,
    pub mic_test_until: Option<Instant>,
    pub new_contact_group: String,
    pub form_note: Option<(String, Instant)>,
    /// Admin page: the phone account section is open.
    pub sip_open: bool,
    /// The settings password was asked for the admin page (not the full window).
    pub admin_pending: bool,
    /// This window is the incoming-call pop-up; `popup_return` is the (card, phone view) to go back to when it was
    /// opened over an existing window, None when the window was started as the pop-up.
    pub popup: bool,
    pub popup_return: Option<(bool, bool)>,
    /// The last few call levels, for the waveform (newest last).
    pub levels: std::collections::VecDeque<f32>,
    /// The ended call's recording (WAV path) once found, and how many ticks it was looked for.
    pub ended_recording: Option<std::path::PathBuf>,
    pub ended_looked: u32,
}

impl PhoneUi {
    pub fn from_settings(s: &crate::settings::Settings) -> Self {
        let mut account = s.phone_account.clone();
        account.password = crate::dpapi::unprotect(&s.phone_password);
        Self { account, mic_volume: 100.0, speaker_volume: 100.0, new_contact_group: crate::settings::CONTACT_GROUPS[2].into(), ..Default::default() }
    }

    pub fn line(&self, i: usize) -> sip_phone::LineSnap {
        self.snap.lines.get(i).cloned().unwrap_or_default()
    }

    pub fn say(&mut self, t: impl Into<String>) {
        self.note = Some((t.into(), Instant::now()));
    }
}

fn send(c: Command) {
    crate::remote::send(crate::ipc::ClientMsg::Phone(c));
}

/// Every Tick: take the engine's snapshot.
pub fn tick(state: &mut MainState) {
    let snap = state.handles.remote.as_ref().map(|l| l.phone.lock().unwrap_or_else(|e| e.into_inner()).clone());
    let Some(snap) = snap else { return };
    let p = &mut state.phone;
    if let Some((n, text)) = snap.note.clone() {
        if n != p.note_seen {
            p.note_seen = n;
            p.say(text);
        }
    }
    // A call rings while the line in front is free: bring it to the front.
    let front_idle = snap.lines.get(p.active).is_none_or(|l| l.state == LineState::Idle);
    if front_idle {
        if let Some(i) = snap.lines.iter().position(|l| l.state == LineState::Ringing) {
            p.active = i;
        }
    }
    if snap.lines.get(p.active).is_none_or(|l| !matches!(l.state, LineState::Connected | LineState::Held)) {
        p.transfer_mode = false;
    }
    // A call ended: the Call ended screen (not for history already there when the window opened).
    let newest = snap.history.first().map(|h| h.id);
    match (p.history_next, newest) {
        (None, _) => p.history_next = Some(newest.map_or(0, |n| n + 1)),
        (Some(next), Some(n)) if n >= next => {
            p.history_next = Some(n + 1);
            if !snap.any_call() {
                p.ended = snap.history.first().cloned().map(|h| (h, Instant::now()));
                p.ended_recording = None;
                p.ended_looked = 0;
                p.sheet = Sheet::None;
            }
        }
        _ => {}
    }
    if snap.any_call() {
        p.ended = None;
    } else if !p.popup && p.ended.as_ref().is_some_and(|(_, t)| t.elapsed() >= ENDED_FOR) {
        p.ended = None;
    }
    let ringing = snap.ringing_line().is_some();
    if ringing && !p.was_ringing {
        p.ring_started = true;
    }
    p.was_ringing = ringing;
    // The transfer sheet closes with the call it was for.
    if p.sheet == Sheet::Transfer && !snap.talking() {
        p.sheet = Sheet::None;
    }
    let level = snap.lines.get(p.active).map_or(0.0, |l| l.level).max(snap.mic_level);
    if p.levels.len() >= 23 {
        p.levels.pop_front();
    }
    p.levels.push_back(if snap.talking() { level } else { 0.0 });
    p.snap = snap;
    if p.note.as_ref().is_some_and(|(_, t)| t.elapsed() >= NOTE_FOR) {
        p.note = None;
    }
    if p.form_note.as_ref().is_some_and(|(_, t)| t.elapsed() >= NOTE_FOR) {
        p.form_note = None;
    }
    if p.mic_test_until.is_some_and(|t| Instant::now() >= t) {
        p.mic_test_until = None;
    }
}

pub fn update(state: &mut MainState, msg: PhoneMsg) {
    use PhoneMsg::*;
    let p = &mut state.phone;
    let a = p.active;
    let line = p.line(a);
    let talking = matches!(line.state, LineState::Connected | LineState::Held);
    match msg {
        DialInput(s) => p.dial = s.chars().take(64).collect(),
        Key(c) => {
            if line.state == LineState::Connected && !p.transfer_mode {
                send(Command::Dtmf { line: a, digit: c });
                p.say(format!("Tone {c}"));
            } else if p.dial.chars().count() < 64 {
                p.dial.push(c);
            }
        }
        Backspace => {
            p.dial.pop();
        }
        CallOrAnswer => call_or_answer(p),
        Hangup => {
            if line.state != LineState::Idle {
                send(Command::Hangup { line: a });
            }
            p.transfer_mode = false;
        }
        SelectLine(i) => {
            if i < LINES && i != a {
                p.active = i;
                p.transfer_mode = false;
                if matches!(p.line(i).state, LineState::Connected | LineState::Held) {
                    send(Command::Focus { line: i });
                }
            }
        }
        Hold => {
            if talking {
                send(Command::Hold { line: a, on: line.state == LineState::Connected });
            } else {
                p.say("Hold works during a call");
            }
        }
        Transfer => {
            if talking {
                p.transfer_mode = !p.transfer_mode;
                p.dial.clear();
                if p.transfer_mode {
                    p.say("Type the number to transfer to, then press Transfer");
                }
            } else {
                p.say("Transfer works during a call");
            }
        }
        Record => {
            if talking {
                send(Command::Record { line: a, on: !line.recording });
            } else {
                p.say("Record works during a call");
            }
        }
        Conference => send(Command::Conference),
        Flash => {
            if line.state == LineState::Connected {
                send(Command::Dtmf { line: a, digit: '!' });
                p.say("Flash sent");
            } else {
                p.say("Flash works during a call");
            }
        }
        Redial => {
            let last = p.last_dialed.clone().or_else(|| p.snap.history.iter().find(|h| h.direction == Direction::Outgoing).map(|h| h.number.clone()));
            match last {
                Some(n) => {
                    p.dial = n;
                    p.transfer_mode = false;
                    call_or_answer(p);
                }
                None => p.say("Nothing to redial yet"),
            }
        }
        ToggleAutoAnswer => send(Command::SetAutoAnswer(!p.snap.auto_answer)),
        ToggleAutoConference => send(Command::SetAutoConference(!p.snap.auto_conference)),
        ToggleDnd => send(Command::SetDnd(!p.snap.dnd)),
        Mute => send(Command::Mute(!p.snap.muted)),
        ToggleAccentOnCalls(on) => {
            state.settings.phone_accent_on_calls = on;
            super::persist(&state.settings);
        }
        MicVolume(v) => {
            p.mic_volume = v;
            send(Command::MicGain(v / 100.0));
        }
        SpeakerVolume(v) => {
            p.speaker_volume = v;
            send(Command::SpeakerGain(v / 100.0));
        }
        ShowSide(s) => p.side = s,
        ContactName(s) => p.new_contact_name = s,
        ContactNumber(s) => p.new_contact_number = s,
        AddContact => {
            let (name, number) = (p.new_contact_name.trim().to_string(), p.new_contact_number.trim().to_string());
            if name.is_empty() || number.is_empty() {
                p.say("Type a name and a number");
            } else {
                p.new_contact_name.clear();
                p.new_contact_number.clear();
                let group = p.new_contact_group.clone();
                state.settings.phone_contacts.push(crate::settings::PhoneContact { name, number, group });
                state.settings.phone_contacts.sort_by_key(|c| c.name.to_lowercase());
                super::persist(&state.settings);
            }
        }
        RemoveContact(i) => {
            if i < state.settings.phone_contacts.len() {
                state.settings.phone_contacts.remove(i);
                super::persist(&state.settings);
            }
        }
        CallNumber(n) => {
            p.transfer_mode = false;
            p.dial = n;
            call_or_answer(p);
        }
        AccountName(s) => p.account.display_name = s,
        AccountUser(s) => p.account.user = s,
        AccountAuthUser(s) => p.account.auth_user = s,
        AccountServer(s) => p.account.server = s,
        AccountPassword(s) => p.account.password = s,
        AccountTransport(t) => p.account.transport = t,
        SignIn => {
            if p.account.user.trim().is_empty() || p.account.server.trim().is_empty() {
                p.say("Type the username and the server first");
                return;
            }
            let account = p.account.clone();
            let mut saved = account.clone();
            saved.password.clear();
            state.settings.phone_account = saved;
            state.settings.phone_password = crate::dpapi::protect(&account.password);
            state.settings.phone_auto_sign_in = true;
            super::persist(&state.settings);
            send(Command::SignIn(account));
        }
        SignOut => {
            send(Command::SignOut);
            state.settings.phone_auto_sign_in = false;
            super::persist(&state.settings);
        }
        ToggleView => {
            state.settings.phone_view = !state.settings.phone_view;
            p.page = Page::Phone;
            p.sheet = Sheet::None;
            super::persist(&state.settings);
        }
        TogglePanel => {
            state.settings.phone_panel = !state.settings.phone_panel;
            super::persist(&state.settings);
        }
        PanelTab(t) => p.panel_tab = t,
        Search(s) => p.search = s.chars().take(40).collect(),
        Filter(f) => p.filter = f,
        SeeAll => p.see_all = !p.see_all,
        OpenSheet(s) => {
            if s == Sheet::Transfer {
                p.transfer_to.clear();
            }
            p.sheet = if p.sheet == s { Sheet::None } else { s };
        }
        CloseSheet => p.sheet = Sheet::None,
        Answer(i) => {
            p.active = i;
            p.ended = None;
            send(Command::Answer { line: i });
        }
        Decline(i) => send(Command::Hangup { line: i }),
        TransferTo(s) => p.transfer_to = s.chars().take(64).collect(),
        QuickTransfer(n) => {
            p.transfer_to = n;
            p.sheet = Sheet::Transfer;
            p.page = Page::Phone;
        }
        TransferNow | TalkFirst => {
            let target = p.transfer_to.trim().to_string();
            if target.is_empty() {
                p.say("Type the extension or number");
                return;
            }
            if !talking {
                p.say("Transfer works during a call");
                return;
            }
            if matches!(msg, TransferNow) {
                send(Command::Transfer { line: a, target });
            } else {
                // The caller waits on hold while the colleague is called on a free line.
                send(Command::Consult { line: a, target });
            }
            p.sheet = Sheet::None;
            p.transfer_to.clear();
        }
        CompleteTransfer => {
            if let Some(i) = consult_line(&p.snap) {
                send(Command::CompleteTransfer { line: i });
            }
        }
        CancelConsult => {
            if let Some(i) = consult_line(&p.snap) {
                send(Command::CancelConsult { line: i });
            }
        }
        NextCall => {
            p.ended = None;
            p.dial.clear();
        }
        Retry => send(Command::Retry),
        ShowPage(pg) => {
            p.page = pg;
            p.sheet = Sheet::None;
        }
        TogglePopup(on) => {
            state.settings.phone_popup = on;
            super::persist(&state.settings);
        }
        TestMic => p.mic_test_until = Some(Instant::now() + MIC_TEST_FOR),
        PlayTest => {
            if !play_test_tone() {
                p.say("Could not play the test sound");
            }
        }
        ExpandPopup => {
            p.popup = false;
            p.popup_return = None;
            p.ended = None;
            state.settings.phone_view = true;
            state.card = true;
            super::persist(&state.settings);
        }
        DismissPopup => {
            p.popup = false;
            p.ended = None;
            if let Some((card, view)) = p.popup_return.take() {
                state.card = card;
                state.settings.phone_view = view;
            }
        }
        ContactGroup(g) => p.new_contact_group = g,
        AccountOpus(on) => p.account.opus = on,
        ToggleSipOpen => p.sip_open = !p.sip_open,
        SaveLiveForm => {} // handled in `gui::update_main` (it owns the live form)
        AdminSettings | LockAdmin => {} // handled in `gui::update` (the password)
        ToggleDark => {
            state.settings.theme_dark = !state.settings.theme_dark;
            super::persist(&state.settings);
        }
    }
}

/// The line calling a colleague in an attended transfer, if any.
pub fn consult_line(s: &Snapshot) -> Option<usize> {
    s.lines.iter().position(|l| l.consult_of.is_some() && l.state != LineState::Idle)
}

/// One second of a soft 660 Hz tone on the Windows default output ("Play test").
fn play_test_tone() -> bool {
    let rate = 16_000u32;
    let n = rate as usize;
    let mut data = Vec::with_capacity(n * 2);
    for i in 0..n {
        let fade = ((i.min(n - i)) as f32 / 800.0).min(1.0);
        let v = (i as f32 * 660.0 * std::f32::consts::TAU / rate as f32).sin() * 0.25 * fade;
        data.extend_from_slice(&((v * 32767.0) as i16).to_le_bytes());
    }
    let mut wav = Vec::with_capacity(44 + data.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&rate.to_le_bytes());
    wav.extend_from_slice(&(rate * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
    wav.extend_from_slice(&data);
    let path = std::env::temp_dir().join("clearspeak-speaker-test.wav");
    std::fs::write(&path, wav).is_ok() && crate::voice_test::play(&path)
}

fn call_or_answer(p: &mut PhoneUi) {
    let a = p.active;
    let line = p.line(a);
    if line.state == LineState::Ringing {
        send(Command::Answer { line: a });
        return;
    }
    let number = p.dial.trim().to_string();
    if p.transfer_mode && matches!(line.state, LineState::Connected | LineState::Held) {
        if number.is_empty() {
            p.say("Type the number to transfer to");
            return;
        }
        send(Command::Transfer { line: a, target: number });
        p.transfer_mode = false;
        p.dial.clear();
        return;
    }
    if number.is_empty() {
        p.say("Type a number first");
        return;
    }
    if p.snap.reg != RegState::On {
        p.say("Sign in first (Account)");
        p.side = Side::Account;
        return;
    }
    let free = if line.state == LineState::Idle { Some(a) } else { p.snap.lines.iter().position(|l| l.state == LineState::Idle) };
    let Some(free) = free else {
        p.say(format!("All {LINES} lines are busy"));
        return;
    };
    send(Command::Dial { line: free, target: number.clone() });
    p.active = free;
    p.last_dialed = Some(number);
    p.dial.clear();
}

/// 01:23 or 1:02:03.
fn clock(s: u32) -> String {
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

fn when(then: u64) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let d = now.saturating_sub(then);
    match d {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", d / 60),
        3600..=86_399 => format!("{} h ago", d / 3600),
        _ => format!("{} d ago", d / 86_400),
    }
}

/// (status line, main line, flags) for the display.
fn display(p: &PhoneUi) -> (String, String, String) {
    let l = p.line(p.active);
    let who = if l.remote_name.is_empty() { l.remote.clone() } else { format!("{} ({})", l.remote_name, l.remote) };
    let timer = clock(l.connected_secs);
    let (status, main) = match l.state {
        LineState::Idle if p.dial.is_empty() => (
            "Ready".to_string(),
            match p.snap.reg {
                RegState::On if !p.snap.user.is_empty() => format!("Your username is: {}", p.snap.user),
                RegState::On => "Ready".to_string(),
                RegState::SigningIn => "Signing in\u{2026}".to_string(),
                RegState::Failed | RegState::Off => "Not signed in".to_string(),
            },
        ),
        LineState::Idle => ("Dialing".to_string(), p.dial.clone()),
        LineState::Calling if l.ringing => ("Ringing\u{2026}".to_string(), who),
        LineState::Calling => ("Calling\u{2026}".to_string(), who),
        LineState::Ringing => ("Incoming call".to_string(), who),
        LineState::Connected if p.transfer_mode => (format!("Transfer {} to", l.remote), if p.dial.is_empty() { "\u{2026}".into() } else { p.dial.clone() }),
        LineState::Connected if l.transferring => ("Transferring\u{2026}".to_string(), who),
        LineState::Connected if l.conf => (format!("Conference \u{00B7} {timer}"), who),
        LineState::Connected if l.remote_hold => (format!("Held by the other side \u{00B7} {timer}"), who),
        LineState::Connected => (format!("Connected \u{00B7} {timer}"), who),
        LineState::Held => (format!("On hold \u{00B7} {timer}"), who),
    };
    let mut flags: Vec<&str> = Vec::new();
    if l.recording {
        flags.push("REC");
    }
    if p.snap.muted {
        flags.push("Muted");
    }
    if p.snap.auto_answer {
        flags.push("Auto answer");
    }
    if p.snap.auto_conference {
        flags.push("Auto conference");
    }
    if p.snap.dnd {
        flags.push("Do not disturb");
    }
    (format!("Line {} \u{00B7} {status}", p.active + 1), main, flags.join("  \u{00B7}  "))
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
    let active = p.line(p.active);

    // Display.
    let (status, main, flags) = display(p);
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
    for i in 0..LINES {
        let l = p.line(i);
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
        fkey("Transfer", p.transfer_mode || active.transferring, PhoneMsg::Transfer),
        fkey("Hold", active.state == LineState::Held, PhoneMsg::Hold),
        fkey("Record", active.recording, PhoneMsg::Record),
        fkey("Conference", active.conf, PhoneMsg::Conference),
    ]
    .spacing(6);
    let keys2 = row![
        fkey("Auto answer", p.snap.auto_answer, PhoneMsg::ToggleAutoAnswer),
        fkey("Auto conf", p.snap.auto_conference, PhoneMsg::ToggleAutoConference),
        fkey("DND", p.snap.dnd, PhoneMsg::ToggleDnd),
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
        fkey("Mute", p.snap.muted, PhoneMsg::Mute),
        fkey("Flash", false, PhoneMsg::Flash),
        fkey("Redial", false, PhoneMsg::Redial),
    ]
    .spacing(6);

    // Volumes and accent.
    let mic_level = if p.snap.muted { 0.0 } else { state.level.clamp(0.0, 1.0) };
    let volumes = column![
        row![
            glyph(icons::MIC, 16.0, t.muted_strong),
            text("Mic").size(13).width(Length::Fixed(56.0)),
            slider(0.0..=200.0, p.mic_volume, |v| m(PhoneMsg::MicVolume(v))).step(5.0_f32).width(Length::Fill),
            progress_bar(0.0..=1.0, mic_level).length(Length::Fixed(56.0)).girth(Length::Fixed(6.0)).style(style::meter),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
        row![
            glyph(icons::SPEAKER, 16.0, t.muted_strong),
            text("Speaker").size(13).width(Length::Fixed(56.0)),
            slider(0.0..=200.0, p.speaker_volume, |v| m(PhoneMsg::SpeakerVolume(v))).step(5.0_f32).width(Length::Fill),
            text(format!("{:.0}%", p.speaker_volume)).size(12).color(t.muted).width(Length::Fixed(56.0)),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
        row![
            glyph(icons::TRANSLATE, 16.0, t.muted_strong),
            column![
                text("Convert my accent on phone calls").size(13),
                text("Accent turns on when a call connects and back off after it.").size(11).color(t.muted),
            ]
            .spacing(2)
            .width(Length::Fill),
            toggler(state.settings.phone_accent_on_calls).on_toggle(|on| m(PhoneMsg::ToggleAccentOnCalls(on))).size(22).style(style::toggle),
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

    let body: Element<'a, Message> = if wide {
        row![container(phone).width(Length::Fixed(420.0)), container(side).width(Length::Fill)].spacing(18).into()
    } else {
        column![phone, side].spacing(18).into()
    };
    scrollable(container(body).padding(iced::Padding { top: 0.0, right: 14.0, bottom: 0.0, left: 0.0 })).into()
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
        Side::Contacts => contacts(state, t),
        Side::Account => account(p, t),
    };
    container(column![tabs, body].spacing(16)).padding(20).width(Length::Fill).style(style::card).into()
}

fn history<'a>(p: &'a PhoneUi, t: &style::Tokens) -> Element<'a, Message> {
    if p.snap.history.is_empty() {
        return text("No calls yet.").size(13).color(t.muted).into();
    }
    let mut col = column![].spacing(10);
    for h in p.snap.history.iter().take(30) {
        let (mark, color) = match h.direction {
            Direction::Outgoing => ("\u{2197} Out", t.primary),
            Direction::Incoming => ("\u{2199} In", t.success),
            Direction::Missed => ("\u{2715} Missed", t.danger),
            Direction::Declined => ("\u{2715} Declined", t.warning),
        };
        let mut detail = vec![when(h.at_secs)];
        if h.secs > 0 {
            detail.push(clock(h.secs));
        }
        if !h.note.is_empty() {
            detail.push(h.note.clone());
        }
        let who = if h.name.is_empty() { h.number.clone() } else { format!("{} ({})", h.name, h.number) };
        col = col.push(
            row![
                text(mark).size(12).font(bold()).color(color).width(Length::Fixed(76.0)),
                column![text(who).size(14), text(detail.join("  \u{00B7}  ")).size(12).color(t.muted)].spacing(2).width(Length::Fill),
                btn(text("Call").size(12)).padding([4, 12]).on_press(m(PhoneMsg::CallNumber(h.number.clone()))).style(style::outline),
            ]
            .spacing(10)
            .align_y(Alignment::Center),
        );
    }
    col.into()
}

fn contacts<'a>(state: &'a MainState, t: &style::Tokens) -> Element<'a, Message> {
    let p = &state.phone;
    let add = row![
        text_input("Name", &p.new_contact_name).on_input(|s| m(PhoneMsg::ContactName(s))).padding([8, 10]).size(13),
        text_input("Number", &p.new_contact_number).on_input(|s| m(PhoneMsg::ContactNumber(s))).on_submit(m(PhoneMsg::AddContact)).padding([8, 10]).size(13),
        btn(text("Add").size(13)).padding([7, 16]).on_press(m(PhoneMsg::AddContact)).style(style::primary),
    ]
    .spacing(8)
    .align_y(Alignment::Center);
    let groups: Vec<String> = crate::settings::CONTACT_GROUPS.iter().map(|g| g.to_string()).collect();
    let group = row![
        text("Group").size(13).color(t.muted),
        iced::widget::pick_list(groups, Some(p.new_contact_group.clone()), |g| m(PhoneMsg::ContactGroup(g))).padding([6, 10]).text_size(13).style(style::select),
        text("Short extensions (up to 6 digits) show whether the colleague is free.").size(11).color(t.muted),
    ]
    .spacing(8)
    .align_y(Alignment::Center);
    let mut col = column![add, group].spacing(10);
    if state.settings.phone_contacts.is_empty() {
        col = col.push(text("No contacts yet. Add a name and number above.").size(13).color(t.muted));
    }
    for (i, c) in state.settings.phone_contacts.iter().enumerate() {
        col = col.push(
            row![
                column![
                    text(c.name.as_str()).size(14).font(bold()),
                    text(format!("{} \u{00B7} {}", c.number, c.group)).size(12).color(t.muted)
                ]
                .spacing(2)
                .width(Length::Fill),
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
            text(label).size(13).width(Length::Fixed(120.0)),
            text_input(ph, value).on_input(move |s| m(msg(s))).secure(secure).padding([8, 10]).size(13),
        ]
        .spacing(10)
        .align_y(Alignment::Center)
        .into()
    };
    let mut transports = row![text("Transport").size(13).width(Length::Fixed(120.0))].spacing(6).align_y(Alignment::Center);
    for tr in Transport::ALL {
        let label = if tr == Transport::Tls { "TLS (soon)" } else { tr.label() };
        transports = transports.push(btn(text(label).size(12)).padding([6, 12]).on_press(m(PhoneMsg::AccountTransport(tr))).style(style::tile(a.transport == tr)));
    }
    let color = match p.snap.reg {
        RegState::On => t.success,
        RegState::SigningIn => t.warning,
        RegState::Failed => t.danger,
        RegState::Off => t.muted,
    };
    let action = match p.snap.reg {
        RegState::Off | RegState::Failed => btn(text("Sign in").size(13)).padding([7, 18]).on_press(m(PhoneMsg::SignIn)).style(style::primary),
        _ => btn(text("Sign out").size(13)).padding([7, 18]).on_press(m(PhoneMsg::SignOut)).style(style::outline),
    };
    let reg_text = if p.snap.reg_text.is_empty() { "Not signed in" } else { p.snap.reg_text.as_str() };
    column![
        field("Display name", "Shown to the people you call", &a.display_name, false, PhoneMsg::AccountName),
        field("Username", "Extension or SIP user, e.g. 1001", &a.user, false, PhoneMsg::AccountUser),
        field("Auth username", "Only if your PBX gives a different one", &a.auth_user, false, PhoneMsg::AccountAuthUser),
        field("Server", "pbx.example.com or 10.0.0.5:5060", &a.server, false, PhoneMsg::AccountServer),
        field("Password", "SIP password", &a.password, true, PhoneMsg::AccountPassword),
        transports,
        row![
            column![
                text("Opus (HD voice)").size(13),
                text("Clearer calls when the PBX has it; G.711 is always offered too.").size(11).color(t.muted)
            ]
            .spacing(2)
            .width(Length::Fill),
            toggler(a.opus).on_toggle(|on| m(PhoneMsg::AccountOpus(on))).size(22).style(style::toggle),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
        row![text(reg_text).size(13).color(color).width(Length::Fill), action].spacing(10).align_y(Alignment::Center),
        text("Saved on this PC (the password encrypted). ClearSpeak signs in again by itself when it starts.").size(12).color(t.muted),
    ]
    .spacing(12)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_formats() {
        assert_eq!(clock(83), "01:23");
        assert_eq!(clock(3723), "1:02:03");
    }

    #[test]
    fn display_follows_the_snapshot() {
        let mut p = PhoneUi::default();
        p.snap.lines = vec![sip_phone::LineSnap::default(); LINES];
        assert_eq!(display(&p).1, "Not signed in");
        p.snap.reg = RegState::On;
        p.snap.user = "1001".into();
        assert_eq!(display(&p).1, "Your username is: 1001");
        p.snap.lines[0] = sip_phone::LineSnap { state: LineState::Connected, remote: "2002".into(), connected_secs: 65, recording: true, ..Default::default() };
        let (status, main, flags) = display(&p);
        assert_eq!(status, "Line 1 \u{00B7} Connected \u{00B7} 01:05");
        assert_eq!(main, "2002");
        assert_eq!(flags, "REC");
    }
}
